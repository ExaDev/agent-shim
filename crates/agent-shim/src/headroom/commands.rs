//! Real host wiring for headroom status, supervisor, trust bundle resolution, and routing commands.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::doctor::{
    AllowlistDrift, EarlierReleaseDaemon, describe_allowlist_drift, diagnose_allowlist_drift,
    parse_installed_commit,
};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::spawn_fault;
use agent_shim_core::stores::read_global_config;
use agent_shim_door::headroom_routing::{
    AllowlistFileProblem, HeadroomSocketTrustPorts, RealHeadroomSocketTrust, RoutingScope,
    RoutingSetting, asks_for_headroom, read_routing_document, reportable_allowlist_file_problem,
    with_routing_choice_document, write_routing_document,
};
use agent_shim_door::keepers::{
    HeadroomStateFiles, HeadroomStateRecord, list_headroom_sessions, remove_headroom_session,
    resolve_serving_headroom_state,
};
use agent_shim_door::provider_route::DoorConfigFs;
#[cfg(not(unix))]
use agent_shim_door::real_port::send_term_signal;
use agent_shim_door::real_port::{
    real_is_process_running, real_run_ps, run_async_sync, send_kill_signal, spawn_detached_self,
};
use agent_shim_door::state::{DoorFs, RealDoorFs, read_front_door_state};
use agent_shim_door::supervisor::{FrontDoorLiveness, front_door_liveness_of};
use agent_shim_host::is_time_zone;
#[cfg(unix)]
use agent_shim_net::http_client::empty_body;
#[cfg(unix)]
use agent_shim_net::http_client::send_uds;
use agent_shim_net::trust::{RealTrustBundleFs, TrustBundle, TrustBundleFs, resolve_trust_bundle};
#[cfg(unix)]
use http::{Request, StatusCode};
use serde_json::{Value, json};

use crate::launcher::real_ports::{RealConfigFs, next_token};

use super::ensure::{
    EnsureHeadroomParams, EnsureHeadroomPorts, EnsuredHeadroom, HeadroomStartError,
    earlier_release_daemon, ensure_headroom, wrap_io_spawner,
};
use super::log_rotation::{
    RealLogRotationFs, real_file_size, real_read_file_tail, rotate_log_if_over,
};
use super::settings::{
    HeadroomGlobalConfig, HeadroomSettings, hash_settings, settings_args, settings_env, settings_of,
};
use super::supervisor::{
    InstallResult, RunSupervisorOptions, StopProcessPrimitives, StopSignal, SupervisorPorts,
    UndeterminedFrontDoor, current_headroom_allowlist_inputs, launch_required_upstreams,
    resolve_supervisor_config, run_supervisor, stop_supervised_process, undetermined_front_doors,
};
use super::{
    HEADROOM_ALLOWLIST_FILE_FLAG, HEADROOM_CA_BUNDLE, HEADROOM_SUPERVISOR_ARGUMENT,
    HEADROOM_TOOL_NAME, append_headroom_log,
};

const HEADROOM_INSTALL_TIMEOUT_MS: u64 = 600_000;
const HEADROOM_LOOKUP_TIMEOUT_MS: u64 = 10_000;
#[cfg(unix)]
const READY_FETCH_TIMEOUT_MS: u64 = 2_000;
const CHILD_POLL_MS: u64 = 10;

/// Session-registry entry paired with zombie-aware launcher liveness.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomSessionStatus {
    pub pid: u32,
    pub started_at: f64,
    pub supervisor_pid: u32,
    pub alive: bool,
}

impl HeadroomSessionStatus {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "startedAt": self.started_at,
            "supervisorPid": self.supervisor_pid,
            "alive": self.alive,
        })
    }
}

/// Read-only snapshot printed by `agent-shim headroom status` (`HeadroomStatus`).
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomStatus {
    pub state: HeadroomStateRecord,
    pub supervisor_alive: bool,
    pub headroom_alive: bool,
    pub sessions: Vec<HeadroomSessionStatus>,
    pub allowlist: Vec<String>,
    pub allowlist_file: String,
    pub allowlist_file_problem: Option<AllowlistFileProblem>,
    pub undetermined_front_doors: Vec<UndeterminedFrontDoor>,
    pub allowlist_drift: Option<AllowlistDrift>,
    pub settings: HeadroomSettings,
    pub settings_drifted: bool,
    pub log_path: String,
    pub log_exists: bool,
}

impl HeadroomStatus {
    /// Serializes `HeadroomStatus` matching TS `JSON.stringify` (omitting unset optional fields).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("state".to_owned(), self.state.to_json());
        obj.insert(
            "supervisorAlive".to_owned(),
            Value::Bool(self.supervisor_alive),
        );
        obj.insert("headroomAlive".to_owned(), Value::Bool(self.headroom_alive));
        obj.insert(
            "sessions".to_owned(),
            Value::Array(
                self.sessions
                    .iter()
                    .map(HeadroomSessionStatus::to_json)
                    .collect(),
            ),
        );
        obj.insert(
            "allowlist".to_owned(),
            Value::Array(self.allowlist.iter().cloned().map(Value::String).collect()),
        );
        obj.insert(
            "allowlistFile".to_owned(),
            Value::String(self.allowlist_file.clone()),
        );
        if let Some(ref drift) = self.allowlist_drift {
            let val = match drift {
                AllowlistDrift::EarlierRelease => json!({ "startedByEarlierRelease": true }),
                AllowlistDrift::File {
                    missing_from_file,
                    stale_in_file,
                    hash_lags,
                } => json!({
                    "missingFromFile": missing_from_file,
                    "staleInFile": stale_in_file,
                    "hashLags": hash_lags,
                }),
            };
            obj.insert("allowlistDrift".to_owned(), val);
        }
        if let Some(ref problem) = self.allowlist_file_problem {
            obj.insert(
                "allowlistFileProblem".to_owned(),
                json!({
                    "message": problem.message,
                    "repairable": problem.repairable,
                }),
            );
        }
        obj.insert(
            "undeterminedFrontDoors".to_owned(),
            Value::Array(
                self.undetermined_front_doors
                    .iter()
                    .map(|d| {
                        json!({
                            "pid": d.pid,
                            "origin": d.origin,
                            "reason": d.reason,
                        })
                    })
                    .collect(),
            ),
        );
        obj.insert("settings".to_owned(), self.settings.to_json());
        obj.insert(
            "settingsDrifted".to_owned(),
            Value::Bool(self.settings_drifted),
        );
        obj.insert("logPath".to_owned(), Value::String(self.log_path.clone()));
        obj.insert("logExists".to_owned(), Value::Bool(self.log_exists));
        Value::Object(obj)
    }
}

/// Process inspection callbacks injected into [`collect_headroom_status`].
pub struct HeadroomStatusProcesses<'a> {
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub command_line: &'a dyn Fn(u32) -> Option<String>,
    pub path_trust: &'a dyn HeadroomSocketTrustPorts,
    pub front_door_liveness: &'a dyn Fn(&[u32]) -> FrontDoorLiveness,
}

/// Collects read-only headroom supervisor, process, allowlist, session, and log status.
///
/// # Errors
///
/// Names the directory of front doors' direct records when it cannot be listed.
pub fn collect_headroom_status(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    processes: &HeadroomStatusProcesses<'_>,
) -> Result<HeadroomStatus, String> {
    let state_files = HeadroomStateFiles {
        state_file: Path::new(&paths.headroom_state_file).to_path_buf(),
        legacy_state_file: Path::new(&paths.headroom_legacy_state_file).to_path_buf(),
    };
    let state = resolve_serving_headroom_state(fs.as_ref(), &state_files, processes.is_running)
        .map(|s| s.state)
        .unwrap_or_default();
    let inputs =
        current_headroom_allowlist_inputs(fs.as_ref(), paths, processes.front_door_liveness)?;
    let allowlist = inputs.front_door_origins.clone();
    let allowlist_content = fs
        .read_file_utf8(Path::new(&paths.headroom_allowlist_file))
        .ok()
        .flatten();
    let earlier_release: Option<EarlierReleaseDaemon> =
        match (state.headroom_pid, state.socket_path.as_deref()) {
            (Some(hr_pid), Some(sock)) if (processes.is_running)(hr_pid) => earlier_release_daemon(
                Arc::clone(&fs),
                paths,
                (processes.command_line)(hr_pid).as_deref(),
                sock,
                state.allowlist_hash.as_deref(),
            ),
            _ => None,
        };
    let allowlist_drift = diagnose_allowlist_drift(
        &allowlist,
        allowlist_content.as_deref(),
        state.allowlist_hash.as_deref(),
        earlier_release,
    );
    let cfg_fs = DoorConfigFs(Arc::clone(&fs));
    let global = read_global_config(&cfg_fs, paths, &is_time_zone)
        .ok()
        .flatten()
        .map(|o| o.value);
    let settings = settings_of(&HeadroomGlobalConfig::from_global_config(global.as_ref()));
    let supervisor_alive = state
        .supervisor_pid
        .is_some_and(|pid| (processes.is_running)(pid));
    let headroom_alive = state
        .headroom_pid
        .is_some_and(|pid| (processes.is_running)(pid));
    let sessions = list_headroom_sessions(fs.as_ref(), Path::new(&paths.headroom_sessions_dir))
        .map_err(|err| format!("could not list {}: {err}", paths.headroom_sessions_dir))?
        .into_iter()
        .map(|s| HeadroomSessionStatus {
            pid: s.pid,
            started_at: s.started_at,
            supervisor_pid: s.supervisor_pid,
            alive: (processes.is_running)(s.pid),
        })
        .collect();
    let allowlist_file_problem = if earlier_release.is_none() {
        reportable_allowlist_file_problem(
            Path::new(&paths.headroom_allowlist_file),
            processes.path_trust,
            state.allowlist_hash.is_some(),
        )
    } else {
        None
    };
    let log_exists = fs
        .lstat_fingerprint(Path::new(&paths.headroom_log_path))
        .ok()
        .flatten()
        .is_some();
    Ok(HeadroomStatus {
        settings_drifted: state
            .settings_hash
            .as_deref()
            .is_some_and(|h| h != hash_settings(&settings)),
        state,
        supervisor_alive,
        headroom_alive,
        sessions,
        allowlist,
        allowlist_file: paths.headroom_allowlist_file.clone(),
        allowlist_file_problem,
        undetermined_front_doors: undetermined_front_doors(&inputs),
        allowlist_drift,
        settings,
        log_path: paths.headroom_log_path.clone(),
        log_exists,
    })
}

fn core_drift_ref(drift: &AllowlistDrift) -> &agent_shim_core::doctor::AllowlistDrift {
    drift
}

/// Formats `HeadroomStatus` for human consumption (`formatHeadroomStatus`).
#[must_use]
pub fn format_headroom_status(status: &HeadroomStatus) -> Vec<String> {
    let mut lines = Vec::new();
    match status.state.supervisor_pid {
        None => lines.push("supervisor: not running (no state recorded)".to_owned()),
        Some(pid) => lines.push(format!(
            "supervisor: pid {pid} ({})",
            if status.supervisor_alive {
                "alive"
            } else {
                "NOT running"
            }
        )),
    }
    match (
        status.state.headroom_pid,
        status.state.socket_path.as_deref(),
    ) {
        (Some(pid), Some(sock)) => {
            let ver = status
                .state
                .version
                .as_deref()
                .map_or_else(String::new, |v| format!(", {v}"));
            lines.push(format!(
                "headroom: pid {pid} ({}), listening on unix socket {sock}{ver}",
                if status.headroom_alive {
                    "alive"
                } else {
                    "NOT running"
                }
            ));
        }
        _ => lines.push("headroom: not running".to_owned()),
    }
    let drift_suffix = match status.allowlist_drift.as_ref() {
        None => String::new(),
        Some(drift) => format!(
            " (DRIFTED: {})",
            describe_allowlist_drift(
                core_drift_ref(drift),
                &status.allowlist_file,
                if status.supervisor_alive {
                    status.state.supervisor_pid
                } else {
                    None
                },
                &status.log_path,
            )
        ),
    };
    let listed = if status.allowlist.is_empty() {
        "none (no front door has served yet)".to_owned()
    } else {
        status.allowlist.join(", ")
    };
    lines.push(format!("allowlist: {listed}{drift_suffix}"));
    if let Some(ref problem) = status.allowlist_file_problem {
        lines.push(if problem.repairable {
            format!(
                "allowlist file: breaks agent-shim's owner-only rule, which its supervisor repairs on its next tick or stops the daemon over: {}",
                problem.message
            )
        } else {
            format!(
                "allowlist file: headroom refuses it, so it admits nothing and every provider request through headroom fails: {}",
                problem.message
            )
        });
    }
    for door in &status.undetermined_front_doors {
        lines.push(format!(
            "front door {}: could not tell whether it is still running ({}), so its direct origin {} stays admitted",
            door.pid, door.reason, door.origin
        ));
    }
    let configured = status.settings.format_entries();
    let settings_drift = if status.settings_drifted {
        " (DRIFTED: the configured settings differ from the running daemon's; a restart is pending)"
    } else {
        ""
    };
    lines.push(format!(
        "settings: {}{settings_drift}",
        if configured.is_empty() {
            "headroom defaults".to_owned()
        } else {
            configured.join(", ")
        }
    ));
    if status.sessions.is_empty() {
        lines.push("sessions: none".to_owned());
    } else {
        let entries: Vec<String> = status
            .sessions
            .iter()
            .map(|s| {
                let dead = if s.alive { "" } else { " (dead)" };
                let sup = if Some(s.supervisor_pid) == status.state.supervisor_pid {
                    String::new()
                } else {
                    format!(" on superseded supervisor {}", s.supervisor_pid)
                };
                format!("{}{dead}{sup}", s.pid)
            })
            .collect();
        lines.push(format!(
            "sessions: {} registered ({})",
            status.sessions.len(),
            entries.join(", ")
        ));
    }
    if let Some(ref err) = status.state.last_error {
        lines.push(format!("last error: {err}"));
    }
    lines.push(format!(
        "daemon log: {}{}",
        status.log_path,
        if status.log_exists {
            ""
        } else {
            " (not created yet)"
        }
    ));
    lines
}

/// Resolves the additive `HEADROOM_CA_BUNDLE` path when a front-door CA exists on the root (`resolveHeadroomTrustBundle`).
///
/// # Errors
///
/// Propagates underlying bundle creation errors when writing a combined bundle fails.
pub fn resolve_headroom_trust_bundle(
    ca_cert_file: &Path,
    bundles_dir: &Path,
    inherited: Option<&str>,
    fs: &dyn TrustBundleFs,
) -> io::Result<Option<TrustBundle>> {
    if !fs.exists(ca_cert_file) {
        return Ok(None);
    }
    resolve_trust_bundle(ca_cert_file, bundles_dir, HEADROOM_CA_BUNDLE, inherited, fs).map(Some)
}

/// Builds the environment handed to `headroom proxy`, stripping ambient host/port/allowlist overrides.
#[must_use]
pub fn headroom_spawn_env(
    parent_env: &BTreeMap<String, String>,
    settings: &HeadroomSettings,
    trust_bundle_path: Option<&str>,
) -> BTreeMap<String, String> {
    let mut env = parent_env.clone();
    for removed in [
        "HEADROOM_HOST",
        "HEADROOM_PORT",
        "HEADROOM_ALLOWED_BASE_URLS",
        "HEADROOM_ALLOWED_BASE_URLS_FILE",
    ] {
        env.remove(removed);
    }
    if !env.contains_key("HEADROOM_HTTP2") {
        env.insert("HEADROOM_HTTP2".to_owned(), "0".to_owned());
    }
    if let Some(bundle) = trust_bundle_path {
        env.insert(HEADROOM_CA_BUNDLE.to_owned(), bundle.to_owned());
    }
    env.extend(settings_env(settings));
    env
}

/// Builds `headroom proxy` arguments for Unix domain socket serving and configured flags.
#[must_use]
pub fn headroom_proxy_args(
    socket_path: &str,
    allowlist_file: &str,
    settings: &HeadroomSettings,
) -> Vec<String> {
    let mut args = vec![
        "proxy".to_owned(),
        "--uds".to_owned(),
        socket_path.to_owned(),
        HEADROOM_ALLOWLIST_FILE_FLAG.to_owned(),
        allowlist_file.to_owned(),
        "--no-rate-limit".to_owned(),
    ];
    args.extend(settings_args(settings));
    args
}

/// Probes `GET /readyz` over the Unix socket with a short timeout (`readyOverSocket`).
pub async fn ready_over_socket(socket_path: &Path) -> bool {
    #[cfg(unix)]
    {
        let Ok(req) = Request::builder()
            .method("GET")
            .uri("http://localhost/readyz")
            .body(empty_body())
        else {
            return false;
        };
        let timeout = Duration::from_millis(READY_FETCH_TIMEOUT_MS);
        matches!(
            tokio::time::timeout(timeout, send_uds(socket_path, req)).await,
            Ok(Ok(resp)) if resp.status() == StatusCode::OK
        )
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        false
    }
}

/// Reads a PID's joined command line on Unix, or `None` when unreadable or non-Unix.
#[must_use]
pub fn real_process_command_line(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        agent_shim_os::process::process_cmdline(pid).map(|args| args.join(" "))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// Classifies recorded front-door supervisor PIDs against a single OS process table snapshot.
#[must_use]
pub fn real_front_door_liveness(pids: &[u32]) -> FrontDoorLiveness {
    front_door_liveness_of(pids, real_run_ps)
}

/// Reads `.vcs_info.commit_id` from PEP 610 `direct_url.json` inside `uv_tool_dir`.
#[must_use]
pub fn read_installed_headroom_commit_in(uv_tool_dir: &Path, fs: &dyn DoorFs) -> Option<String> {
    let lib_dir = uv_tool_dir.join(HEADROOM_TOOL_NAME).join("lib");
    let pythons = fs.readdir(&lib_dir).ok()?;
    for python in pythons {
        let site_packages = lib_dir.join(python).join("site-packages");
        let Ok(entries) = fs.readdir(&site_packages) else {
            continue;
        };
        for entry in entries {
            if entry.starts_with("headroom_ai-") && entry.ends_with(".dist-info") {
                let raw = fs
                    .read_file_utf8(&site_packages.join(entry).join("direct_url.json"))
                    .ok()
                    .flatten();
                return raw.as_deref().and_then(parse_installed_commit);
            }
        }
    }
    None
}

enum CommandSyncOutcome {
    Exited {
        status: ExitStatus,
        stdout: String,
        stderr: String,
    },
    TimedOut {
        stdout: String,
        stderr: String,
    },
    SpawnError(io::Error),
}

fn spawn_sync_with_timeout(program: &str, args: &[&str], timeout: Duration) -> CommandSyncOutcome {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return CommandSyncOutcome::SpawnError(err),
    };
    let out_reader = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let err_reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(CHILD_POLL_MS));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    if timed_out {
        return CommandSyncOutcome::TimedOut { stdout, stderr };
    }
    match status {
        Some(status) => CommandSyncOutcome::Exited {
            status,
            stdout,
            stderr,
        },
        None => CommandSyncOutcome::SpawnError(io::Error::other("child status unavailable")),
    }
}

/// Runs `uv tool dir` and extracts the installed headroom git commit if recorded.
#[must_use]
pub fn read_installed_headroom_commit() -> Option<String> {
    let outcome = spawn_sync_with_timeout(
        "uv",
        &["tool", "dir"],
        Duration::from_millis(HEADROOM_LOOKUP_TIMEOUT_MS),
    );
    match outcome {
        CommandSyncOutcome::Exited { status, stdout, .. } if status.success() => {
            let dir = Path::new(stdout.trim());
            read_installed_headroom_commit_in(dir, &RealDoorFs)
        }
        _ => None,
    }
}

/// Tracks child headroom daemon processes owned by this supervisor, reaping exits immediately
/// via waiter threads and killing any live children on abrupt shutdown.
#[derive(Debug, Default)]
pub struct OwnedHeadroomTracker {
    live_pids: Mutex<HashSet<u32>>,
    exited_pids: Mutex<HashSet<u32>>,
}

impl OwnedHeadroomTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `child` and spawns a lightweight reaper thread recording exit into `exited_pids`.
    pub fn watch(&self, tracker: &Arc<Self>, paths: LayoutPaths, mut child: Child) -> u32 {
        let pid = child.id();
        self.live_pids.lock().expect("lock").insert(pid);
        let tracker = Arc::clone(tracker);
        let _ = std::thread::Builder::new()
            .name(format!("headroom-reap-{pid}"))
            .spawn(move || {
                let status = child.wait();
                tracker.live_pids.lock().expect("lock").remove(&pid);
                tracker.exited_pids.lock().expect("lock").insert(pid);
                let detail = match status {
                    Ok(st) => match st.code() {
                        Some(code) => format!("code {code}"),
                        None => "signal".to_owned(),
                    },
                    Err(err) => err.to_string(),
                };
                append_headroom_log(
                    &paths,
                    &format!(
                        "{} agent-shim headroom supervisor: headroom exited ({detail})\n",
                        current_utc_iso()
                    ),
                );
            });
        pid
    }

    #[must_use]
    pub fn is_running(&self, pid: u32) -> bool {
        !self.exited_pids.lock().expect("lock").contains(&pid) && real_is_process_running(pid)
    }

    /// Force-kills every still-live owned headroom child PID (`SIGKILL` / `taskkill`).
    pub fn kill_all(&self) {
        let pids: Vec<u32> = self
            .live_pids
            .lock()
            .expect("lock")
            .iter()
            .copied()
            .collect();
        for pid in pids {
            send_kill_signal(pid);
        }
    }
}

fn current_utc_iso() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor());
    iso_of(now_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

fn epoch_ms_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor())
}

fn environment_map() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

fn spawn_headroom_child(
    paths: &LayoutPaths,
    socket_path: &str,
    allowlist_file: &str,
    settings: &HeadroomSettings,
    tracker: &Arc<OwnedHeadroomTracker>,
) -> Result<u32, String> {
    let parent_env = environment_map();
    let trust = resolve_headroom_trust_bundle(
        Path::new(&paths.frontdoor_ca_cert_file),
        Path::new(&paths.frontdoor_ca_bundles_dir),
        parent_env.get(HEADROOM_CA_BUNDLE).map(String::as_str),
        &RealTrustBundleFs,
    )
    .map_err(|err| format!("failed to prepare headroom trust bundle: {err}"))?;

    std::fs::create_dir_all(&paths.logs_dir)
        .map_err(|err| format!("failed to prepare headroom log directory: {err}"))?;
    if let Some(ref bundle) = trust
        && let Some(ref warn) = bundle.warning
    {
        append_headroom_log(paths, &format!("{} {warn}\n", current_utc_iso()));
    }

    let stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.headroom_log_path)
        .map_err(|err| {
            format!(
                "failed to open headroom log {}: {err}",
                paths.headroom_log_path
            )
        })?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|err| format!("failed to clone headroom log fd: {err}"))?;

    let args = headroom_proxy_args(socket_path, allowlist_file, settings);
    let env_map = headroom_spawn_env(
        &parent_env,
        settings,
        trust.as_ref().map(|b| b.path.to_string_lossy()).as_deref(),
    );

    #[cfg(unix)]
    let child = {
        use std::ffi::{OsStr, OsString};
        let arg_os: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let env_os: Vec<(OsString, OsString)> = env_map
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        agent_shim_os::process::spawn_detached(agent_shim_os::process::SpawnDetachedSpec {
            program: OsStr::new("headroom"),
            args: &arg_os,
            cwd: None,
            env_clear: true,
            envs: &env_os,
            stdin: Stdio::null(),
            stdout: Stdio::from(stdout_file),
            stderr: Stdio::from(stderr_file),
        })
        .map_err(|err| spawn_fault::detached_failure("headroom", &err))?
    };

    #[cfg(windows)]
    let child = {
        use std::ffi::OsStr;
        let arg_os: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let env_os: Vec<(&OsStr, &OsStr)> = env_map
            .iter()
            .map(|(k, v)| (OsStr::new(k.as_str()), OsStr::new(v.as_str())))
            .collect();
        agent_shim_win::process::spawn_detached(agent_shim_win::process::SpawnDetachedSpec {
            program: OsStr::new("headroom"),
            args: &arg_os,
            cwd: None,
            env_clear: true,
            envs: &env_os,
            stdin: Stdio::null(),
            stdout: Stdio::from(stdout_file),
            stderr: Stdio::from(stderr_file),
        })
        .map_err(|err| spawn_fault::detached_failure("headroom", &err))?
    };

    Ok(tracker.watch(tracker, paths.clone(), child))
}

/// Production [`SupervisorPorts`] wired to OS processes, filesystem, and UDS `/readyz` probe.
#[must_use]
pub fn real_supervisor_ports(
    paths: LayoutPaths,
    tracker: Arc<OwnedHeadroomTracker>,
) -> SupervisorPorts {
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let paths_log = paths.clone();
    let paths_tail = paths.clone();
    let paths_rot = paths.clone();
    let paths_cfg = paths.clone();
    let paths_spawn = paths.clone();
    let paths_stop = paths.clone();
    let paths_inst = paths.clone();
    let paths_out = paths.clone();
    let tracker_run = Arc::clone(&tracker);
    let tracker_spawn = Arc::clone(&tracker);
    let tracker_stop = Arc::clone(&tracker);

    SupervisorPorts {
        fs,
        paths,
        own_pid: std::process::id(),
        now_ms: Arc::new(epoch_ms_f64),
        sleep_ms: Arc::new(|ms| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            })
        }),
        is_running: Arc::new(move |pid| tracker_run.is_running(pid)),
        front_door_liveness: Arc::new(real_front_door_liveness),
        daemon_log_size: Arc::new(move || {
            real_file_size(Path::new(&paths_log.headroom_log_path)).map_err(|e| e.to_string())
        }),
        read_daemon_log_tail: Arc::new(move |from, max| {
            real_read_file_tail(Path::new(&paths_tail.headroom_log_path), from, max)
                .map_err(|e| e.to_string())
        }),
        rotate_daemon_log: Arc::new(move |limits| {
            rotate_log_if_over(
                &RealLogRotationFs,
                Path::new(&paths_rot.headroom_log_path),
                limits,
            )
            .map_err(|e| e.to_string())
        }),
        daemon_command_line: Arc::new(real_process_command_line),
        socket_trust: Arc::new(RealHeadroomSocketTrust),
        spawn_headroom: Arc::new(move |sock, al, settings| {
            spawn_headroom_child(&paths_spawn, sock, al, settings, &tracker_spawn)
        }),
        read_config: Arc::new(move || {
            let fs = DoorConfigFs(Arc::new(RealDoorFs));
            let global = read_global_config(&fs, &paths_cfg, &is_time_zone)
                .map_err(|e| e.to_string())?
                .map(|o| o.value);
            Ok(resolve_supervisor_config(
                &HeadroomGlobalConfig::from_global_config(global.as_ref()),
            ))
        }),
        stop_process: Arc::new(move |pid| {
            let tracker_ref = Arc::clone(&tracker_stop);
            let outcome = stop_supervised_process(
                pid,
                &StopProcessPrimitives {
                    signal: &|target, sig| {
                        #[cfg(unix)]
                        {
                            let os_sig = match sig {
                                StopSignal::Term => agent_shim_os::process::OsSignal::Term,
                                StopSignal::Kill => agent_shim_os::process::OsSignal::Kill,
                            };
                            agent_shim_os::process::send_signal(target, os_sig).map_err(|_| ())
                        }
                        #[cfg(not(unix))]
                        {
                            match sig {
                                StopSignal::Term => send_term_signal(target),
                                StopSignal::Kill => send_kill_signal(target),
                            }
                            Ok(())
                        }
                    },
                    is_running: &|p| tracker_ref.is_running(p),
                    wait_ms: &|ms| std::thread::sleep(Duration::from_millis(ms)),
                    now_ms: &epoch_ms_f64,
                },
            );
            if outcome == super::supervisor::StopOutcome::StillRunning {
                append_headroom_log(
                    &paths_stop,
                    &format!(
                        "{} agent-shim headroom supervisor: pid {pid} survived SIGKILL within its grace; it is stuck uninterruptibly\n",
                        current_utc_iso()
                    ),
                );
            }
        }),
        ready: Arc::new(|sock| Box::pin(async move { ready_over_socket(Path::new(&sock)).await })),
        install: Arc::new(move |spec| {
            match spawn_sync_with_timeout(
                "uv",
                &["tool", "install", spec],
                Duration::from_millis(HEADROOM_INSTALL_TIMEOUT_MS),
            ) {
                CommandSyncOutcome::SpawnError(err) => InstallResult {
                    ok: false,
                    error: Some(format!(
                        "uv is not installed or not on PATH ({})",
                        spawn_fault::failure("spawnSync", "uv", &err)
                    )),
                },
                CommandSyncOutcome::TimedOut { stdout, stderr } => {
                    if !stdout.is_empty() {
                        append_headroom_log(&paths_inst, &stdout);
                    }
                    if !stderr.is_empty() {
                        append_headroom_log(&paths_inst, &stderr);
                    }
                    InstallResult {
                        ok: false,
                        error: Some(format!(
                            "uv tool install did not finish within {HEADROOM_INSTALL_TIMEOUT_MS}ms and was stopped"
                        )),
                    }
                }
                CommandSyncOutcome::Exited {
                    status,
                    stdout,
                    stderr,
                } => {
                    if !stdout.is_empty() {
                        append_headroom_log(&paths_inst, &stdout);
                    }
                    if !stderr.is_empty() {
                        append_headroom_log(&paths_inst, &stderr);
                    }
                    if status.success() {
                        InstallResult {
                            ok: true,
                            error: None,
                        }
                    } else {
                        InstallResult {
                            ok: false,
                            error: Some(format!(
                                "uv tool install exited {}",
                                status.code().unwrap_or(1)
                            )),
                        }
                    }
                }
            }
        }),
        headroom_version: Arc::new(|| {
            match spawn_sync_with_timeout(
                "headroom",
                &["--version"],
                Duration::from_millis(HEADROOM_LOOKUP_TIMEOUT_MS),
            ) {
                CommandSyncOutcome::Exited { status, stdout, .. } if status.success() => {
                    Some(stdout.trim().to_owned())
                }
                _ => None,
            }
        }),
        installed_commit: Arc::new(read_installed_headroom_commit),
        log: Arc::new(move |line| {
            append_headroom_log(&paths_out, &format!("{} {line}\n", current_utc_iso()));
        }),
    }
}

/// Runs the `__headroom-supervisor` daemon loop until completion or termination signal, killing owned children before exiting so no orphan headroom proxy lingers. Returns the status to exit with.
///
/// # Errors
///
/// Returns [`ConfigStoreError`] when the global configuration cannot be read.
pub fn run_headroom_supervisor_command(paths: &LayoutPaths) -> Result<i32, ConfigStoreError> {
    let fs = DoorConfigFs(Arc::new(RealDoorFs));
    let global = read_global_config(&fs, paths, &is_time_zone)?.map(|o| o.value);
    let config =
        resolve_supervisor_config(&HeadroomGlobalConfig::from_global_config(global.as_ref()));
    let paths_owned = paths.clone();
    let tracker = Arc::new(OwnedHeadroomTracker::new());
    let tracker_run = Arc::clone(&tracker);
    let tracker_cleanup = Arc::clone(&tracker);

    let code = run_async_sync(move || async move {
        let ports = real_supervisor_ports(paths_owned, tracker_run);
        let sup_fut = run_supervisor(config, ports, RunSupervisorOptions::default());
        tokio::pin!(sup_fut);

        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            let mut int =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
            tokio::select! {
                res = &mut sup_fut => res,
                _ = async {
                    match (term.as_mut(), int.as_mut()) {
                        (Some(t), Some(i)) => tokio::select! { _ = t.recv() => {}, _ = i.recv() => {} },
                        (Some(t), None) => { let _ = t.recv().await; }
                        (None, Some(i)) => { let _ = i.recv().await; }
                        (None, None) => std::future::pending::<()>().await,
                    }
                } => 0,
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                res = &mut sup_fut => res,
                _ = tokio::signal::ctrl_c() => 0,
            }
        }
    });

    tracker_cleanup.kill_all();
    Ok(code)
}

/// Ensures the real headroom supervisor/daemon is serving on `paths`, registering `launcher_pid`.
///
/// # Errors
///
/// Returns [`HeadroomStartError`] when supervisor bring-up or allowlist gating fails.
pub fn real_ensure_headroom(
    paths: &LayoutPaths,
    launcher_pid: u32,
    routes_provider: bool,
) -> Result<EnsuredHeadroom, HeadroomStartError> {
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let ports = EnsureHeadroomPorts {
        fs: Arc::clone(&fs),
        is_running: Arc::new(real_is_process_running),
        now_ms: Arc::new(epoch_ms_f64),
        sleep_ms: Arc::new(|ms| std::thread::sleep(Duration::from_millis(ms))),
        daemon_command_line: Arc::new(real_process_command_line),
        spawn_supervisor: wrap_io_spawner(|layout| {
            spawn_detached_self(
                layout,
                &[HEADROOM_SUPERVISOR_ARGUMENT],
                Path::new(&layout.headroom_log_path),
            )
            .map_err(io::Error::other)
        }),
    };
    let paths_up = paths.clone();
    let req_fn = move || launch_required_upstreams(&RealDoorFs, &paths_up);
    ensure_headroom(EnsureHeadroomParams {
        paths,
        launcher_pid,
        ports: &ports,
        required_upstreams: if routes_provider { Some(&req_fn) } else { None },
    })
}

/// CLI options shared by `agent-shim headroom enable|disable`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeadroomRoutingOptions {
    pub session: Option<String>,
    pub now: bool,
    pub json: bool,
}

/// Output of `agent-shim headroom enable|disable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadroomRoutingResult {
    pub action: &'static str,
    pub scope: RoutingScope,
    pub immediately: bool,
}

impl HeadroomRoutingResult {
    /// Serializes matching agent-shim 18's `{ action, scope, immediately }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let scope_json = match &self.scope {
            RoutingScope::Global => json!({ "kind": "global" }),
            RoutingScope::Session(id) => json!({ "kind": "session", "sessionId": id }),
        };
        json!({
            "action": self.action,
            "scope": scope_json,
            "immediately": self.immediately,
        })
    }

    /// Formats the human-readable single-line confirmation.
    #[must_use]
    pub fn format_line(&self) -> String {
        let covers = match &self.scope {
            RoutingScope::Global => "every session without its own setting".to_owned(),
            RoutingScope::Session(id) => format!("session {id}"),
        };
        let when = if self.immediately {
            "from its next request, rewriting its prompt cache once"
        } else {
            "at each session's next cache boundary"
        };
        format!("headroom {} for {covers}, {when}", self.action)
    }
}

/// Errors produced by `agent-shim headroom enable|disable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadroomRoutingError {
    Usage(String),
    Start(HeadroomStartError),
    Io(String),
}

impl fmt::Display for HeadroomRoutingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Io(msg) => f.write_str(msg),
            Self::Start(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for HeadroomRoutingError {}

/// Side-effect ports injected into [`execute_headroom_routing`].
pub struct HeadroomRoutingPorts<'a> {
    pub fs: Arc<dyn DoorFs>,
    /// Where the routing setting is read and written: the configuration store, whose files keep the modes of the files beside them.
    pub config_fs: &'a dyn ConfigFs,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub now_ms: &'a dyn Fn() -> f64,
    pub ensure_for_door:
        &'a dyn Fn(&LayoutPaths, u32) -> Result<EnsuredHeadroom, HeadroomStartError>,
}

/// Executes `agent-shim headroom enable|disable` logic.
///
/// # Errors
///
/// Returns `Usage` when enabling while no front door is serving, `Start` if headroom bring-up
/// fails, or `Io` on file read/write failure.
pub fn execute_headroom_routing(
    paths: &LayoutPaths,
    via_headroom: bool,
    options: &HeadroomRoutingOptions,
    ports: &HeadroomRoutingPorts<'_>,
) -> Result<HeadroomRoutingResult, HeadroomRoutingError> {
    let scope = match options.session.as_deref() {
        Some(id) => RoutingScope::Session(id.to_owned()),
        None => RoutingScope::Global,
    };
    let door_pid = read_front_door_state(
        ports.fs.as_ref(),
        Path::new(&paths.frontdoor_state_file),
        false,
    )
    .ok()
    .flatten()
    .and_then(|s| s.supervisor_pid)
    .filter(|&pid| (ports.is_running)(pid));

    if via_headroom && door_pid.is_none() {
        return Err(HeadroomRoutingError::Usage(
            "no front door is serving, so nothing is routed yet; start a launch, then enable headroom for its sessions.".to_owned(),
        ));
    }

    let (current, ignored) =
        read_routing_document(ports.config_fs, Path::new(&paths.headroom_routing_file))
            .map_err(|err| HeadroomRoutingError::Io(err.to_string()))?;
    let document = with_routing_choice_document(
        &current,
        &scope,
        via_headroom,
        options.now,
        (ports.now_ms)(),
    );
    let setting = RoutingSetting::from_json(&document).ok_or_else(|| {
        HeadroomRoutingError::Io("the routing setting is not one this release writes".to_owned())
    })?;
    if via_headroom && let Some(pid) = door_pid {
        (ports.ensure_for_door)(paths, pid).map_err(HeadroomRoutingError::Start)?;
    }
    write_routing_document(
        ports.config_fs,
        Path::new(&paths.headroom_routing_file),
        &document,
        &ignored,
        std::process::id(),
        &next_token(),
    )
    .map_err(|err| HeadroomRoutingError::Io(err.to_string()))?;
    if !asks_for_headroom(&setting)
        && let Some(pid) = door_pid
    {
        remove_headroom_session(
            ports.fs.as_ref(),
            Path::new(&paths.headroom_sessions_dir),
            pid,
        );
    }

    Ok(HeadroomRoutingResult {
        action: if via_headroom { "enabled" } else { "disabled" },
        scope,
        immediately: options.now,
    })
}

/// Real `headroom enable` / `disable` runner against disk and live processes.
///
/// # Errors
///
/// Propagates [`HeadroomRoutingError`].
pub fn run_headroom_routing_command(
    paths: &LayoutPaths,
    via_headroom: bool,
    options: &HeadroomRoutingOptions,
) -> Result<HeadroomRoutingResult, HeadroomRoutingError> {
    let ensure =
        |layout: &LayoutPaths, door_pid: u32| real_ensure_headroom(layout, door_pid, false);
    let ports = HeadroomRoutingPorts {
        fs: Arc::new(RealDoorFs),
        config_fs: &RealConfigFs,
        is_running: &real_is_process_running,
        now_ms: &epoch_ms_f64,
        ensure_for_door: &ensure,
    };
    execute_headroom_routing(paths, via_headroom, options, &ports)
}

/// Real `headroom status` snapshot collector against disk and live processes.
///
/// # Errors
///
/// Returns the store's refusal when the global configuration is not valid JSON or does not validate, as agent-shim 18 does, since the settings the daemon would be started with come from it, and what [`collect_headroom_status`] returns.
pub fn run_headroom_status_command(paths: &LayoutPaths) -> Result<HeadroomStatus, String> {
    read_global_config(&RealConfigFs, paths, &is_time_zone).map_err(|err| err.to_string())?;
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    collect_headroom_status(
        fs,
        paths,
        &HeadroomStatusProcesses {
            is_running: &real_is_process_running,
            command_line: &real_process_command_line,
            path_trust: &RealHeadroomSocketTrust,
            front_door_liveness: &real_front_door_liveness,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shim_core::config_store::MemoryConfigFs;
    use agent_shim_core::doctor::hash_allowlist;
    use agent_shim_door::headroom_routing::{SocketKind, SocketPathStat, headroom_socket_path};
    use agent_shim_door::keepers::{
        HeadroomSessionRecord, write_allowlist_file, write_headroom_session, write_headroom_state,
    };
    use agent_shim_door::state::{
        FileFingerprint, FrontDoorState, write_front_door_direct_record, write_front_door_state,
    };
    use agent_shim_net::x509::{generate_ca, now_unix_secs};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    const SUPERVISOR_PID: u32 = 11;
    const HEADROOM_PID: u32 = 12;
    const SESSION_PID: u32 = 13;
    const DOOR_DIRECT_PORT: u16 = 50123;
    const MOVED_DOOR_DIRECT_PORT: u16 = 50999;

    #[derive(Default)]
    struct MemFs {
        files: Mutex<BTreeMap<String, String>>,
        dirs: Mutex<BTreeSet<String>>,
    }

    impl DoorFs for MemFs {
        fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
            Ok(self
                .files
                .lock()
                .expect("lock")
                .get(&path.to_string_lossy().into_owned())
                .cloned())
        }

        fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
            self.files
                .lock()
                .expect("lock")
                .insert(path.to_string_lossy().into_owned(), content.to_owned());
            Ok(())
        }

        fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
            let k = path.to_string_lossy().into_owned();
            let mut files = self.files.lock().expect("lock");
            if files.contains_key(&k) {
                return Ok(false);
            }
            files.insert(k, content.to_owned());
            Ok(true)
        }

        fn mkdirp(&self, dir: &Path) -> io::Result<()> {
            self.dirs
                .lock()
                .expect("lock")
                .insert(dir.to_string_lossy().into_owned());
            Ok(())
        }

        fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
            self.mkdirp(dir)
        }

        fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
            let prefix = format!("{}/", dir.to_string_lossy().trim_end_matches('/'));
            let mut entries = BTreeSet::new();
            for k in self.files.lock().expect("lock").keys() {
                if let Some(rest) = k.strip_prefix(&prefix)
                    && let Some(first) = rest.split('/').next()
                    && !first.is_empty()
                {
                    entries.insert(first.to_owned());
                }
            }
            Ok(entries.into_iter().collect())
        }

        fn remove_recursive(&self, path: &Path) -> io::Result<()> {
            let target = path.to_string_lossy().into_owned();
            let prefix = format!("{target}/");
            self.files
                .lock()
                .expect("lock")
                .retain(|k, _| k != &target && !k.starts_with(&prefix));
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

    struct StaticTrust {
        allowlist_file: String,
        overrides: BTreeMap<String, SocketPathStat>,
    }

    impl HeadroomSocketTrustPorts for StaticTrust {
        fn platform(&self) -> &str {
            "linux"
        }

        fn current_uid(&self) -> u32 {
            1000
        }

        fn lstat(&self, target: &Path) -> Option<SocketPathStat> {
            let key = target.to_string_lossy().into_owned();
            if let Some(ov) = self.overrides.get(&key) {
                return Some(*ov);
            }
            if key == "/" {
                return Some(SocketPathStat {
                    kind: SocketKind::Dir,
                    uid: 0,
                    mode: 0o755,
                });
            }
            if key == self.allowlist_file {
                return Some(SocketPathStat {
                    kind: SocketKind::File,
                    uid: 1000,
                    mode: 0o600,
                });
            }
            Some(SocketPathStat {
                kind: SocketKind::Dir,
                uid: 1000,
                mode: 0o700,
            })
        }

        fn readlink(&self, _target: &Path) -> Option<PathBuf> {
            None
        }
    }

    fn alive_world() -> (LayoutPaths, Arc<MemFs>, BTreeSet<u32>, String, Vec<String>) {
        let paths = LayoutPaths::build("/home/testuser/.agent-shim");
        let sock = headroom_socket_path(&paths, SUPERVISOR_PID)
            .to_string_lossy()
            .into_owned();
        let door_origin = format!("http://127.0.0.1:{DOOR_DIRECT_PORT}");
        let allowlist = vec![door_origin];
        let fs = Arc::new(MemFs::default());
        fs.mkdirp(Path::new(&paths.providers_dir)).unwrap();
        fs.write_file_private(
            Path::new(&format!("{}/z.json", paths.providers_dir)),
            r#"{"displayName":"GLM","baseUrl":"https://api.z.ai/api/anthropic","credential":{"sources":[{"env":"Z_API_TOKEN"}]}}"#,
        )
        .unwrap();
        write_headroom_state(
            fs.as_ref(),
            Path::new(&paths.headroom_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(SUPERVISOR_PID),
                headroom_pid: Some(HEADROOM_PID),
                socket_path: Some(sock.clone()),
                version: Some("headroom 0.39.1".to_owned()),
                allowlist_hash: Some(hash_allowlist(&allowlist)),
                ..HeadroomStateRecord::default()
            },
        )
        .unwrap();
        write_front_door_state(
            fs.as_ref(),
            Path::new(&paths.frontdoor_state_file),
            &FrontDoorState {
                direct_port: Some(DOOR_DIRECT_PORT),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        write_allowlist_file(
            fs.as_ref(),
            Path::new(&paths.headroom_allowlist_file),
            &allowlist,
        )
        .unwrap();
        write_headroom_session(
            fs.as_ref(),
            Path::new(&paths.headroom_sessions_dir),
            &HeadroomSessionRecord {
                pid: SESSION_PID,
                started_at: 1000.0,
                supervisor_pid: SUPERVISOR_PID,
            },
        )
        .unwrap();
        let alive = BTreeSet::from([SUPERVISOR_PID, HEADROOM_PID, SESSION_PID]);
        (paths, fs, alive, sock, allowlist)
    }

    #[test]
    fn collect_and_format_headroom_status_matches_ts_tests() {
        let (paths, fs, alive, sock, allowlist) = alive_world();
        let trust = StaticTrust {
            allowlist_file: paths.headroom_allowlist_file.clone(),
            overrides: BTreeMap::new(),
        };
        let cmd = format!(
            "python -m headroom.cli proxy --uds {sock} --allowed-base-urls-file {} --no-rate-limit",
            paths.headroom_allowlist_file
        );
        let status = collect_headroom_status(
            fs.clone(),
            &paths,
            &HeadroomStatusProcesses {
                is_running: &|p| alive.contains(&p),
                command_line: &|_| Some(cmd.clone()),
                path_trust: &trust,
                front_door_liveness: &|pids| FrontDoorLiveness {
                    doors: pids.iter().copied().collect(),
                    unknown: BTreeMap::new(),
                },
            },
        )
        .unwrap();
        assert!(status.supervisor_alive);
        assert!(status.headroom_alive);
        assert_eq!(status.allowlist, allowlist);
        assert_eq!(status.allowlist_drift, None);
        let lines = format_headroom_status(&status);
        assert_eq!(
            lines[0],
            format!("supervisor: pid {SUPERVISOR_PID} (alive)")
        );
        assert_eq!(
            lines[1],
            format!(
                "headroom: pid {HEADROOM_PID} (alive), listening on unix socket {sock}, headroom 0.39.1"
            )
        );
        assert_eq!(
            lines[2],
            format!("allowlist: http://127.0.0.1:{DOOR_DIRECT_PORT}")
        );
        assert_eq!(lines[3], "settings: headroom defaults");
        assert_eq!(lines[4], format!("sessions: 1 registered ({SESSION_PID})"));
        assert_eq!(
            lines.last().unwrap(),
            &format!("daemon log: {} (not created yet)", paths.headroom_log_path)
        );

        // Unrepairable home directory break surfaces immediately.
        let mut bad_home = BTreeMap::new();
        bad_home.insert(
            "/home/testuser".to_owned(),
            SocketPathStat {
                kind: SocketKind::Dir,
                uid: 1000,
                mode: 0o775,
            },
        );
        let bad_trust = StaticTrust {
            allowlist_file: paths.headroom_allowlist_file.clone(),
            overrides: bad_home,
        };
        let bad_status = collect_headroom_status(
            fs.clone(),
            &paths,
            &HeadroomStatusProcesses {
                is_running: &|p| alive.contains(&p),
                command_line: &|_| Some(cmd.clone()),
                path_trust: &bad_trust,
                front_door_liveness: &|pids| FrontDoorLiveness {
                    doors: pids.iter().copied().collect(),
                    unknown: BTreeMap::new(),
                },
            },
        )
        .unwrap();
        assert_eq!(
            bad_status
                .allowlist_file_problem
                .as_ref()
                .map(|p| p.repairable),
            Some(false)
        );

        // Undetermined front door stays admitted and named in formatted output.
        write_front_door_direct_record(
            fs.as_ref(),
            Path::new(&paths.frontdoor_direct_records_dir),
            agent_shim_door::state::FrontDoorDirectRecord {
                pid: 7004,
                direct_port: MOVED_DOOR_DIRECT_PORT,
            },
        )
        .unwrap();
        let unk_status = collect_headroom_status(
            fs,
            &paths,
            &HeadroomStatusProcesses {
                is_running: &|p| alive.contains(&p),
                command_line: &|_| Some(cmd.clone()),
                path_trust: &trust,
                front_door_liveness: &|pids| FrontDoorLiveness {
                    doors: BTreeSet::new(),
                    unknown: pids
                        .iter()
                        .map(|&p| (p, "ps timed out".to_owned()))
                        .collect(),
                },
            },
        )
        .unwrap();
        assert_eq!(unk_status.undetermined_front_doors.len(), 1);
        assert!(
            format_headroom_status(&unk_status)
                .iter()
                .any(|l| l.contains("could not tell whether it is still running (ps timed out)"))
        );
    }

    #[test]
    fn a_status_is_read_from_an_earlier_releases_record_only_without_one_of_this() {
        let (paths, fs, alive, sock, _) = alive_world();
        let trust = |home_mode| StaticTrust {
            allowlist_file: paths.headroom_allowlist_file.clone(),
            overrides: BTreeMap::from([(
                "/home/testuser".to_owned(),
                SocketPathStat {
                    kind: SocketKind::Dir,
                    uid: 1000,
                    mode: home_mode,
                },
            )]),
        };
        let status = |fs: &Arc<MemFs>, alive: &BTreeSet<u32>, trust: &StaticTrust| {
            collect_headroom_status(
                fs.clone(),
                &paths,
                &HeadroomStatusProcesses {
                    is_running: &|pid| alive.contains(&pid),
                    command_line: &|_| None,
                    path_trust: trust,
                    front_door_liveness: &|pids| FrontDoorLiveness {
                        doors: pids.iter().copied().collect(),
                        unknown: BTreeMap::new(),
                    },
                },
            )
            .unwrap()
        };
        let legacy = |supervisor: u32, socket: &str| {
            write_headroom_state(
                fs.as_ref(),
                Path::new(&paths.headroom_legacy_state_file),
                &HeadroomStateRecord {
                    supervisor_pid: Some(supervisor),
                    headroom_pid: Some(HEADROOM_PID),
                    socket_path: Some(socket.to_owned()),
                    ..HeadroomStateRecord::default()
                },
            )
            .unwrap();
        };
        legacy(SESSION_PID, "/another.sock");
        let shared = status(&fs, &alive, &trust(0o700));
        assert_eq!(shared.state.socket_path.as_deref(), Some(sock.as_str()));

        fs.remove_recursive(Path::new(&paths.headroom_state_file))
            .unwrap();
        legacy(SUPERVISOR_PID, &sock);
        let earlier = status(&fs, &alive, &trust(0o700));
        assert!(earlier.supervisor_alive && earlier.headroom_alive);
        assert_eq!(earlier.state.socket_path.as_deref(), Some(sock.as_str()));

        // With no daemon serving, only what no launch could repair is reported.
        let (none, nobody) = (Arc::new(MemFs::default()), BTreeSet::new());
        let absent = status(&none, &nobody, &trust(0o700));
        assert!(!absent.supervisor_alive && absent.allowlist.is_empty());
        assert!(absent.allowlist_file_problem.is_none());
        let refused = status(&none, &nobody, &trust(0o775));
        assert_eq!(
            refused
                .allowlist_file_problem
                .map(|problem| problem.repairable),
            Some(false)
        );
    }

    #[test]
    fn spawn_env_proxy_args_trust_bundle_and_routing_commands_work() {
        let env = headroom_spawn_env(
            &BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin".to_owned()),
                ("HEADROOM_HOST".to_owned(), "0.0.0.0".to_owned()),
                ("HEADROOM_PORT".to_owned(), "8787".to_owned()),
                (
                    "HEADROOM_ALLOWED_BASE_URLS".to_owned(),
                    "https://ex.com".to_owned(),
                ),
                (
                    "HEADROOM_ALLOWED_BASE_URLS_FILE".to_owned(),
                    "/x".to_owned(),
                ),
            ]),
            &HeadroomSettings::default(),
            None,
        );
        assert_eq!(env.get("HEADROOM_HTTP2").map(String::as_str), Some("0"));
        assert!(!env.contains_key("HEADROOM_HOST"));
        assert!(!env.contains_key("HEADROOM_PORT"));
        assert!(!env.contains_key("HEADROOM_ALLOWED_BASE_URLS"));
        assert!(!env.contains_key("HEADROOM_ALLOWED_BASE_URLS_FILE"));

        let args = headroom_proxy_args(
            "/tmp/s.sock",
            "/tmp/allowlist.txt",
            &HeadroomSettings {
                mode: Some(super::super::settings::HeadroomMode::Token),
                ..HeadroomSettings::default()
            },
        );
        assert_eq!(
            args,
            vec![
                "proxy",
                "--uds",
                "/tmp/s.sock",
                "--allowed-base-urls-file",
                "/tmp/allowlist.txt",
                "--no-rate-limit",
                "--mode",
                "token",
            ]
        );

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("as-hr-trust-{}-{nanos}", std::process::id()));
        let layout = LayoutPaths::build(&dir.to_string_lossy());
        assert_eq!(
            resolve_headroom_trust_bundle(
                Path::new(&layout.frontdoor_ca_cert_file),
                Path::new(&layout.frontdoor_ca_bundles_dir),
                None,
                &RealTrustBundleFs,
            )
            .unwrap(),
            None
        );
        std::fs::create_dir_all(&layout.frontdoor_ca_dir).unwrap();
        let ca = generate_ca(now_unix_secs()).unwrap();
        std::fs::write(&layout.frontdoor_ca_cert_file, &ca.cert_pem).unwrap();
        let bundle = resolve_headroom_trust_bundle(
            Path::new(&layout.frontdoor_ca_cert_file),
            Path::new(&layout.frontdoor_ca_bundles_dir),
            None,
            &RealTrustBundleFs,
        )
        .unwrap()
        .unwrap();
        assert_eq!(bundle.path, Path::new(&layout.frontdoor_ca_cert_file));
        let _ = std::fs::remove_dir_all(&dir);

        // Routing commands: global disable without door succeeds; enable without door fails; enable with door succeeds & registers door session.
        let r_paths = LayoutPaths::build("/home/testuser/.agent-shim");
        let fs = Arc::new(MemFs::default());
        let ensured_pids = Mutex::new(Vec::new());
        let routing_fs = MemoryConfigFs::new();
        let ports = HeadroomRoutingPorts {
            fs: fs.clone(),
            config_fs: &routing_fs,
            is_running: &|p| p == 900,
            now_ms: &|| 9.0,
            ensure_for_door: &|_, pid| {
                ensured_pids.lock().expect("lock").push(pid);
                Ok(EnsuredHeadroom {
                    socket_path: "/home/testuser/.agent-shim/headroom/run/1.sock".to_owned(),
                })
            },
        };
        let disable_res = execute_headroom_routing(
            &r_paths,
            false,
            &HeadroomRoutingOptions {
                session: None,
                now: false,
                json: false,
            },
            &ports,
        )
        .unwrap();
        assert_eq!(disable_res.action, "disabled");
        let disable_sess = execute_headroom_routing(
            &r_paths,
            false,
            &HeadroomRoutingOptions {
                session: Some("abc".to_owned()),
                now: true,
                json: false,
            },
            &ports,
        )
        .unwrap();
        assert!(disable_sess.immediately);
        let enable_err =
            execute_headroom_routing(&r_paths, true, &HeadroomRoutingOptions::default(), &ports)
                .unwrap_err();
        assert!(matches!(enable_err, HeadroomRoutingError::Usage(_)));

        write_front_door_state(
            fs.as_ref(),
            Path::new(&r_paths.frontdoor_state_file),
            &FrontDoorState {
                supervisor_pid: Some(900),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        let enable_ok =
            execute_headroom_routing(&r_paths, true, &HeadroomRoutingOptions::default(), &ports)
                .unwrap();
        assert_eq!(enable_ok.action, "enabled");
        assert_eq!(*ensured_pids.lock().expect("lock"), vec![900]);
    }

    #[test]
    fn read_installed_headroom_commit_reads_pep610_direct_url() {
        let fs = MemFs::default();
        let root = Path::new("/uv/tools");
        let dist = root
            .join(HEADROOM_TOOL_NAME)
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("headroom_ai-0.39.1.dist-info");
        fs.write_file_private(
            &dist.join("direct_url.json"),
            r#"{"url":"https://github.com/ExaDev/headroom","vcs_info":{"vcs":"git","commit_id":"2DFA958E47814533751CDD0C5362D8F352EC5B75"}}"#,
        )
        .unwrap();
        assert_eq!(
            read_installed_headroom_commit_in(root, &fs).as_deref(),
            Some("2dfa958e47814533751cdd0c5362d8f352ec5b75")
        );
    }
}
