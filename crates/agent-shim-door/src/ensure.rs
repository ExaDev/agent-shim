//! Client/launcher coordination ensuring the front-door daemon is serving, authenticates over TLS against the local CA, speaks a compatible wire protocol, and supports zero-downtime `SIGUSR2` handover and forced replacement.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_net::http_server::random_uuid_v4;
use agent_shim_net::probe::ListenerVerdict;

use crate::replacement::{
    ReplacementFacts, ReplacementReason, ReplacementSignal, RequestedReplacementReason,
    replacement_line,
};
use crate::state::{
    DoorFs, FRONT_DOOR_HANDOVER_PROTOCOL, FRONT_DOOR_PROTOCOL, FrontDoorSession,
    FrontDoorSessionDetails, list_front_door_sessions, read_front_door_state, read_start_lock,
    remove_front_door_session, write_front_door_session,
};

/// Maximum cold-start wait for a launched front door (`FRONTDOOR_START_TIMEOUT_MS = 30_000`).
pub const FRONTDOOR_START_TIMEOUT_MS: u64 = 30_000;
/// Launcher poll cadence while waiting on `state.json` / exit (`FRONTDOOR_LAUNCHER_POLL_MS = 100`).
pub const FRONTDOOR_LAUNCHER_POLL_MS: u64 = 100;
/// Consecutive authentication failures before a listener is treated as wedged/foreign (`3`).
pub const FRONTDOOR_PROBE_ATTEMPTS: usize = 3;
/// Grace period after `SIGTERM` before escalating to `SIGKILL` (`5_000ms`).
pub const FRONTDOOR_EXIT_GRACE_MS: u64 = 5_000;

/// Returned when the front door fails to start, authenticate, or replace in time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontDoorStartError(pub String);

impl fmt::Display for FrontDoorStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FrontDoorStartError {}

/// Callback spawning a detached front-door supervisor process and returning its PID.
pub type SpawnSupervisorFn = Arc<dyn Fn(&LayoutPaths) -> Result<u32, String> + Send + Sync>;

/// Side-effect ports injected into [`ensure_front_door`], [`start_front_door`], and
/// [`restart_front_door`].
pub struct EnsureFrontDoorPorts {
    pub fs: Arc<dyn DoorFs>,
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub sleep: Arc<dyn Fn(u64) + Send + Sync>,
    pub spawn_supervisor: SpawnSupervisorFn,
    pub verify_listener: Arc<dyn Fn(u16) -> ListenerVerdict + Send + Sync>,
    pub stop_supervisor: Arc<dyn Fn(u32) + Send + Sync>,
    pub request_handover: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    pub record_replacement: Arc<dyn Fn(&str) + Send + Sync>,
    pub kill_supervisor: Arc<dyn Fn(u32) + Send + Sync>,
    pub is_front_door_supervisor: Arc<dyn Fn(u32) -> bool + Send + Sync>,
}

impl std::fmt::Debug for EnsureFrontDoorPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnsureFrontDoorPorts")
            .field("has_handover", &self.request_handover.is_some())
            .finish_non_exhaustive()
    }
}

/// Inputs to [`ensure_front_door`].
pub struct EnsureFrontDoorParams {
    pub paths: LayoutPaths,
    pub launcher_pid: u32,
    pub ports: EnsureFrontDoorPorts,
    pub replace: Option<RequestedReplacementReason>,
    pub session: Option<FrontDoorSessionDetails>,
}

impl std::fmt::Debug for EnsureFrontDoorParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnsureFrontDoorParams")
            .field("launcher_pid", &self.launcher_pid)
            .field("replace", &self.replace)
            .finish_non_exhaustive()
    }
}

/// Registered coordinates handed to a routed launch after [`ensure_front_door`] succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsuredFrontDoor {
    pub port: u16,
    pub connect_port: u16,
    pub token: String,
    pub supervisor_pid: u32,
}

/// Outcome of [`start_front_door`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartFrontDoorResult {
    AlreadyRunning { pid: u32 },
    Started { pid: u32 },
}

/// Outcome of [`restart_front_door`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartFrontDoorResult {
    NotRunning,
    Restarted { previous_pid: u32, pid: u32 },
}

/// Ensures the front-door daemon is running and healthy, registering `params.launcher_pid` in
/// `frontdoor/sessions/` and returning its capability token and listener ports.
///
/// # Errors
///
/// Returns [`FrontDoorStartError`] if startup fails, a freshly spawned door fails authentication,
/// an older door refuses to exit within deadline, or the startup deadline expires.
#[allow(clippy::too_many_lines)]
pub fn ensure_front_door(
    params: &EnsureFrontDoorParams,
) -> Result<EnsuredFrontDoor, FrontDoorStartError> {
    let paths = &params.paths;
    let ports = &params.ports;
    let frontdoor_dir = Path::new(&paths.frontdoor_dir);
    let state_file = Path::new(&paths.frontdoor_state_file);
    let lock_file = Path::new(&paths.frontdoor_lock_file);
    let sessions_dir = Path::new(&paths.frontdoor_sessions_dir);

    let started_at = (ports.now)();
    let mut deadline = started_at.saturating_add(FRONTDOOR_START_TIMEOUT_MS);
    let mut spawned = false;
    let mut replaced = false;
    let mut distrusted = HashSet::<u32>::new();
    let mut last_rejection: Option<String> = None;
    let mut busy_door: Option<(u32, usize)> = None;

    // A registry that cannot be listed is not an empty one: a door counted as idle on its word would be stopped under the sessions it serves.
    let live_sessions_on = |door_pid: u32| -> Result<usize, FrontDoorStartError> {
        let sessions =
            list_front_door_sessions(ports.fs.as_ref(), sessions_dir).map_err(|err| {
                FrontDoorStartError(format!(
                    "could not list the sessions the front door serves in {}: {err}",
                    paths.frontdoor_sessions_dir
                ))
            })?;
        Ok(sessions
            .into_iter()
            .filter(|s| {
                s.pid != params.launcher_pid
                    && (ports.is_running)(s.pid)
                    && (s.supervisor_pid.is_none()
                        || s.supervisor_pid == Some(door_pid)
                        || s.supervisor_pid.is_some_and(|sp| !(ports.is_running)(sp)))
            })
            .count())
    };

    let verify_with_retry = |port: u16| -> ListenerVerdict {
        let mut verdict = (ports.verify_listener)(port);
        for _attempt in 1..FRONTDOOR_PROBE_ATTEMPTS {
            if verdict.is_ok() {
                break;
            }
            (ports.sleep)(FRONTDOOR_LAUNCHER_POLL_MS);
            verdict = (ports.verify_listener)(port);
        }
        verdict
    };

    let record_replacement = |door_pid: u32,
                              door_protocol: u64,
                              reason: ReplacementReason,
                              signal: ReplacementSignal|
     -> Result<(), FrontDoorStartError> {
        let line = replacement_line(ReplacementFacts {
            reason,
            signal,
            launcher_pid: params.launcher_pid,
            launcher_protocol: FRONT_DOOR_PROTOCOL,
            door_pid,
            door_protocol,
            live_sessions: live_sessions_on(door_pid)?,
        });
        (ports.record_replacement)(&line);
        Ok(())
    };

    let stop_and_await_exit = |supervisor_pid: u32,
                               door_protocol: u64,
                               reason: ReplacementReason,
                               failure: &str,
                               cur_deadline: u64|
     -> Result<(), FrontDoorStartError> {
        record_replacement(
            supervisor_pid,
            door_protocol,
            reason,
            ReplacementSignal::SigTerm,
        )?;
        (ports.stop_supervisor)(supervisor_pid);
        let grace_ends = (ports.now)().saturating_add(FRONTDOOR_EXIT_GRACE_MS);
        let mut killed = false;
        let holds_addresses = || -> bool {
            (ports.is_running)(supervisor_pid)
                && read_front_door_state(ports.fs.as_ref(), state_file, false)
                    .ok()
                    .flatten()
                    .and_then(|s| s.supervisor_pid)
                    == Some(supervisor_pid)
        };
        while holds_addresses() {
            let now_ms = (ports.now)();
            if !killed && now_ms >= grace_ends {
                record_replacement(
                    supervisor_pid,
                    door_protocol,
                    reason,
                    ReplacementSignal::SigKill,
                )?;
                (ports.kill_supervisor)(supervisor_pid);
                killed = true;
            }
            if (ports.now)() >= cur_deadline {
                return Err(FrontDoorStartError(format!(
                    "{failure}. Daemon log: {}",
                    paths.frontdoor_log_path
                )));
            }
            (ports.sleep)(FRONTDOOR_LAUNCHER_POLL_MS);
        }
        Ok(())
    };

    let register_session = |supervisor_pid: u32,
                            port: u16,
                            connect_port: u16|
     -> Result<EnsuredFrontDoor, FrontDoorStartError> {
        let token = random_uuid_v4();
        let session = FrontDoorSession {
            pid: params.launcher_pid,
            started_at: (ports.now)(),
            token: token.clone(),
            supervisor_pid: Some(supervisor_pid),
            session_id: params
                .session
                .as_ref()
                .map(|d| d.session_id.clone())
                .filter(|s| !s.is_empty()),
            identity: params.session.as_ref().and_then(|d| d.identity.clone()),
            models: params.session.as_ref().and_then(|d| d.models.clone()),
            config_dir: params.session.as_ref().and_then(|d| d.config_dir.clone()),
            claude_version: params
                .session
                .as_ref()
                .and_then(|d| d.claude_version.clone()),
        };
        write_front_door_session(ports.fs.as_ref(), sessions_dir, &session)
            .map_err(|err| FrontDoorStartError(format!("failed to register session: {err}")))?;
        Ok(EnsuredFrontDoor {
            port,
            connect_port,
            token,
            supervisor_pid,
        })
    };

    loop {
        let state = read_front_door_state(ports.fs.as_ref(), state_file, false)
            .ok()
            .flatten();
        let supervisor_pid = state.as_ref().and_then(|s| s.supervisor_pid);

        if let Some(sup_pid) = supervisor_pid
            && !distrusted.contains(&sup_pid)
            && (ports.is_running)(sup_pid)
        {
            if let Some(ref st) = state
                && let (Some(port), Some(connect_port)) = (st.port, st.connect_port)
            {
                if sup_pid == params.launcher_pid
                    && params.replace.is_none()
                    && (ports.is_front_door_supervisor)(sup_pid)
                {
                    return register_session(sup_pid, port, connect_port);
                }

                let verdict = verify_with_retry(port);
                let door_protocol = st.protocol.unwrap_or(0);
                if verdict.is_ok()
                    && !replaced
                    && !spawned
                    && (params.replace.is_some() || door_protocol < FRONT_DOOR_PROTOCOL)
                {
                    if let Some(req_reason) = params.replace
                        && door_protocol >= FRONT_DOOR_HANDOVER_PROTOCOL
                        && let Some(ref request_handover) = ports.request_handover
                        && (ports.is_front_door_supervisor)(sup_pid)
                    {
                        record_replacement(
                            sup_pid,
                            door_protocol,
                            req_reason.into(),
                            ReplacementSignal::SigUsr2,
                        )?;
                        request_handover(sup_pid);
                        let ext = FRONTDOOR_START_TIMEOUT_MS + FRONTDOOR_EXIT_GRACE_MS;
                        let wait_ends = (ports.now)().saturating_add(ext);
                        deadline = deadline.saturating_add(ext);
                        while (ports.is_running)(sup_pid)
                            && read_front_door_state(ports.fs.as_ref(), state_file, false)
                                .ok()
                                .flatten()
                                .and_then(|s| s.supervisor_pid)
                                == Some(sup_pid)
                        {
                            if (ports.now)() >= wait_ends {
                                stop_and_await_exit(
                                    sup_pid,
                                    door_protocol,
                                    req_reason.into(),
                                    &format!(
                                        "the front door (pid {sup_pid}) did not act on a request to hand its listeners over, and did not exit when asked to"
                                    ),
                                    deadline,
                                )?;
                                break;
                            }
                            (ports.sleep)(FRONTDOOR_LAUNCHER_POLL_MS);
                        }
                    } else {
                        let reason = params
                            .replace
                            .map_or(ReplacementReason::ProtocolOlder, ReplacementReason::from);
                        stop_and_await_exit(
                            sup_pid,
                            door_protocol,
                            reason,
                            &format!(
                                "the front door (pid {sup_pid}, protocol {door_protocol}; this launcher speaks protocol {FRONT_DOOR_PROTOCOL}) was asked to be replaced and did not exit"
                            ),
                            deadline,
                        )?;
                    }
                    replaced = true;
                    continue;
                }

                if verdict.is_ok() {
                    return register_session(sup_pid, port, connect_port);
                }

                let reason = verdict.reason().unwrap_or("unknown");
                let msg = format!(
                    "the listener on 127.0.0.1:{port} (recorded for pid {sup_pid}) failed authentication: {reason}"
                );
                if spawned {
                    return Err(FrontDoorStartError(format!(
                        "{msg}; refusing to send this session's credentials to it. Daemon log: {}",
                        paths.frontdoor_log_path
                    )));
                }
                last_rejection = Some(msg);

                if (ports.is_front_door_supervisor)(sup_pid) {
                    let stranded = live_sessions_on(sup_pid)?;
                    if params.replace.is_some() && !replaced {
                        stop_and_await_exit(
                            sup_pid,
                            door_protocol,
                            ReplacementReason::ProbeFailedRestart,
                            &format!(
                                "the front door (pid {sup_pid}) stopped answering and did not exit when asked to"
                            ),
                            deadline,
                        )?;
                        replaced = true;
                        continue;
                    }
                    if stranded > 0 {
                        busy_door = Some((sup_pid, stranded));
                    } else {
                        stop_and_await_exit(
                            sup_pid,
                            door_protocol,
                            ReplacementReason::ProbeFailedIdle,
                            &format!(
                                "the front door (pid {sup_pid}) stopped answering and did not exit when asked to"
                            ),
                            deadline,
                        )?;
                        continue;
                    }
                } else {
                    distrusted.insert(sup_pid);
                    continue;
                }
            }
            if let Some(ref last_error) = state.as_ref().and_then(|s| s.last_error.clone()) {
                return Err(FrontDoorStartError(format!(
                    "the front door reported a fatal error and is not serving: {last_error} (daemon log: {})",
                    paths.frontdoor_log_path
                )));
            }
        } else if !spawned {
            let unlocked = |err: io::Error| {
                FrontDoorStartError(format!(
                    "the front door could not be started: {} could not be created: {err}",
                    paths.frontdoor_lock_file
                ))
            };
            ports.fs.mkdirp(frontdoor_dir).map_err(unlocked)?;
            let lock_body = serde_json::json!({
                "pid": params.launcher_pid,
                "at": (ports.now)()
            })
            .to_string()
                + "\n";
            if ports
                .fs
                .write_file_exclusive(lock_file, &lock_body)
                .map_err(unlocked)?
            {
                (ports.spawn_supervisor)(paths).map_err(FrontDoorStartError)?;
                spawned = true;
            } else {
                let lock = read_start_lock(ports.fs.as_ref(), lock_file);
                if lock.is_none_or(|l| !(ports.is_running)(l.pid)) {
                    ports.fs.remove_recursive(lock_file).map_err(unlocked)?;
                    continue;
                }
            }
        }

        if (ports.now)() >= deadline {
            let budget = deadline.saturating_sub(started_at);
            let last_error = state.as_ref().and_then(|s| s.last_error.as_deref());
            let err_suffix = last_error.map_or_else(String::new, |e| format!(" (last error: {e})"));
            let rej_suffix = last_rejection
                .as_deref()
                .map_or_else(String::new, |r| format!(" ({r})"));
            let busy_suffix = busy_door.map_or_else(String::new, |(_pid, count)| {
                format!(
                    ". It was not replaced because {count} live session(s) are using it and would lose their connections; run `agent-shim frontdoor restart` to replace it deliberately"
                )
            });
            return Err(FrontDoorStartError(format!(
                "the front door did not become ready within {budget}ms{err_suffix}{rej_suffix}{busy_suffix}. Daemon log: {}",
                paths.frontdoor_log_path
            )));
        }

        (ports.sleep)(FRONTDOOR_LAUNCHER_POLL_MS);
    }
}

/// Starts a front door when none is serving, without leaving a launcher session record behind.
///
/// # Errors
///
/// Returns [`FrontDoorStartError`] if ensuring fails or `state.json` lacks a supervisor PID.
pub fn start_front_door(
    paths: &LayoutPaths,
    pid: u32,
    ports: EnsureFrontDoorPorts,
) -> Result<StartFrontDoorResult, FrontDoorStartError> {
    let state_file = Path::new(&paths.frontdoor_state_file);
    let sessions_dir = Path::new(&paths.frontdoor_sessions_dir);
    if let Some(prev) = read_front_door_state(ports.fs.as_ref(), state_file, false)
        .ok()
        .flatten()
        .and_then(|s| s.supervisor_pid)
        && (ports.is_running)(prev)
    {
        return Ok(StartFrontDoorResult::AlreadyRunning { pid: prev });
    }

    let params = EnsureFrontDoorParams {
        paths: paths.clone(),
        launcher_pid: pid,
        ports,
        replace: None,
        session: None,
    };
    let ensure_res = ensure_front_door(&params);
    remove_front_door_session(params.ports.fs.as_ref(), sessions_dir, pid);
    ensure_res?;

    let started_pid = read_front_door_state(params.ports.fs.as_ref(), state_file, false)
        .ok()
        .flatten()
        .and_then(|s| s.supervisor_pid)
        .ok_or_else(|| {
            FrontDoorStartError(format!(
                "the front door was started but its state records no supervisor. Daemon log: {}",
                paths.frontdoor_log_path
            ))
        })?;
    Ok(StartFrontDoorResult::Started { pid: started_pid })
}

/// Replaces a serving front door cleanly (using `SIGUSR2` handover when supported) without starting one when none is running.
///
/// # Errors
///
/// Returns [`FrontDoorStartError`] if replacement fails or the new state omits `supervisor_pid`.
pub fn restart_front_door(
    paths: &LayoutPaths,
    pid: u32,
    reason: RequestedReplacementReason,
    ports: EnsureFrontDoorPorts,
) -> Result<RestartFrontDoorResult, FrontDoorStartError> {
    let state_file = Path::new(&paths.frontdoor_state_file);
    let sessions_dir = Path::new(&paths.frontdoor_sessions_dir);
    let Some(previous_pid) = read_front_door_state(ports.fs.as_ref(), state_file, false)
        .ok()
        .flatten()
        .and_then(|s| s.supervisor_pid)
    else {
        return Ok(RestartFrontDoorResult::NotRunning);
    };
    if !(ports.is_running)(previous_pid) {
        return Ok(RestartFrontDoorResult::NotRunning);
    }

    let params = EnsureFrontDoorParams {
        paths: paths.clone(),
        launcher_pid: pid,
        ports,
        replace: Some(reason),
        session: None,
    };
    let ensure_res = ensure_front_door(&params);
    remove_front_door_session(params.ports.fs.as_ref(), sessions_dir, pid);
    ensure_res?;

    let new_pid = read_front_door_state(params.ports.fs.as_ref(), state_file, false)
        .ok()
        .flatten()
        .and_then(|s| s.supervisor_pid)
        .ok_or_else(|| {
            FrontDoorStartError(format!(
                "the front door was replaced but its state records no supervisor. Daemon log: {}",
                paths.frontdoor_log_path
            ))
        })?;
    Ok(RestartFrontDoorResult::Restarted {
        previous_pid,
        pid: new_pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{FrontDoorState, RealDoorFs, write_front_door_state};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempHome {
        root: PathBuf,
        paths: LayoutPaths,
    }

    impl TempHome {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "agent-shim-ensure-test-{tag}-{}-{n}",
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

    #[test]
    fn cold_start_clears_dead_lock_spawns_and_registers_session() {
        let home = TempHome::new("cold");
        let fs = Arc::new(RealDoorFs);
        fs.mkdirp(Path::new(&home.paths.frontdoor_dir)).unwrap();
        // Stale lock held by dead pid 999.
        fs.write_file_private(
            Path::new(&home.paths.frontdoor_lock_file),
            "{\"pid\":999,\"at\":1}\n",
        )
        .unwrap();

        let clock = Arc::new(AtomicU64::new(1000));
        let alive = Arc::new(Mutex::new(HashSet::<u32>::new()));
        let alive_check = Arc::clone(&alive);
        let alive_spawn = Arc::clone(&alive);
        let fs_spawn = Arc::clone(&fs);
        let clk_sleep = Arc::clone(&clock);
        let clk_now = Arc::clone(&clock);

        let ensured = ensure_front_door(&EnsureFrontDoorParams {
            paths: home.paths.clone(),
            launcher_pid: 42,
            ports: EnsureFrontDoorPorts {
                fs: fs.clone(),
                is_running: Arc::new(move |pid| alive_check.lock().unwrap().contains(&pid)),
                now: Arc::new(move || clk_now.load(Ordering::Relaxed)),
                sleep: Arc::new(move |ms| {
                    clk_sleep.fetch_add(ms, Ordering::Relaxed);
                }),
                spawn_supervisor: Arc::new(move |paths| {
                    alive_spawn.lock().unwrap().insert(500);
                    write_front_door_state(
                        fs_spawn.as_ref(),
                        Path::new(&paths.frontdoor_state_file),
                        &FrontDoorState {
                            protocol: Some(FRONT_DOOR_PROTOCOL),
                            supervisor_pid: Some(500),
                            port: Some(18100),
                            connect_port: Some(18101),
                            direct_port: Some(18102),
                            ..FrontDoorState::default()
                        },
                    )
                    .unwrap();
                    Ok(500)
                }),
                verify_listener: Arc::new(|port| {
                    if port == 18100 {
                        ListenerVerdict::Ok
                    } else {
                        ListenerVerdict::Failed {
                            reason: "wrong port".to_owned(),
                        }
                    }
                }),
                stop_supervisor: Arc::new(|_| {}),
                request_handover: None,
                record_replacement: Arc::new(|_| {}),
                kill_supervisor: Arc::new(|_| {}),
                is_front_door_supervisor: Arc::new(|pid| pid == 500),
            },
            replace: None,
            session: Some(FrontDoorSessionDetails {
                session_id: "sess-42".to_owned(),
                identity: Some("id-work".to_owned()),
                ..FrontDoorSessionDetails::default()
            }),
        })
        .unwrap();

        assert_eq!(ensured.port, 18100);
        assert_eq!(ensured.connect_port, 18101);
        assert_eq!(ensured.supervisor_pid, 500);
        let listed =
            list_front_door_sessions(fs.as_ref(), Path::new(&home.paths.frontdoor_sessions_dir))
                .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].pid, 42);
    }

    #[test]
    fn self_pid_shortcut_skips_listener_probe() {
        let home = TempHome::new("self-pid");
        let fs = Arc::new(RealDoorFs);
        write_front_door_state(
            fs.as_ref(),
            Path::new(&home.paths.frontdoor_state_file),
            &FrontDoorState {
                protocol: Some(FRONT_DOOR_PROTOCOL),
                supervisor_pid: Some(500),
                port: Some(18200),
                connect_port: Some(18201),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        let probe_called = Arc::new(AtomicBool::new(false));
        let pc = Arc::clone(&probe_called);

        let ensured = ensure_front_door(&EnsureFrontDoorParams {
            paths: home.paths.clone(),
            launcher_pid: 500,
            ports: EnsureFrontDoorPorts {
                fs,
                is_running: Arc::new(|pid| pid == 500),
                now: Arc::new(|| 1000),
                sleep: Arc::new(|_| {}),
                spawn_supervisor: Arc::new(|_| Err("should not spawn".to_owned())),
                verify_listener: Arc::new(move |_| {
                    pc.store(true, Ordering::SeqCst);
                    ListenerVerdict::Failed {
                        reason: "would block self".to_owned(),
                    }
                }),
                stop_supervisor: Arc::new(|_| {}),
                request_handover: None,
                record_replacement: Arc::new(|_| {}),
                kill_supervisor: Arc::new(|_| {}),
                is_front_door_supervisor: Arc::new(|pid| pid == 500),
            },
            replace: None,
            session: None,
        })
        .unwrap();

        assert!(!probe_called.load(Ordering::SeqCst));
        assert_eq!(ensured.port, 18200);
        assert_eq!(ensured.supervisor_pid, 500);
    }

    #[test]
    fn restart_uses_handover_when_supported_and_busy_door_refuses_without_replace() {
        let home = TempHome::new("handover-busy");
        let fs = Arc::new(RealDoorFs);
        write_front_door_state(
            fs.as_ref(),
            Path::new(&home.paths.frontdoor_state_file),
            &FrontDoorState {
                protocol: Some(FRONT_DOOR_PROTOCOL),
                supervisor_pid: Some(500),
                port: Some(18300),
                connect_port: Some(18301),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        write_front_door_session(
            fs.as_ref(),
            Path::new(&home.paths.frontdoor_sessions_dir),
            &FrontDoorSession {
                pid: 700,
                started_at: 100,
                token: "live-700".to_owned(),
                supervisor_pid: Some(500),
                session_id: Some("s700".to_owned()),
                identity: None,
                models: None,
                config_dir: None,
                claude_version: None,
            },
        )
        .unwrap();

        // When probes fail while pid 700 is alive and replace=None, ensure refuses without signalling pid 500.
        let signalled = Arc::new(AtomicBool::new(false));
        let sig = Arc::clone(&signalled);
        let clk = Arc::new(AtomicU64::new(0));
        let clk2 = Arc::clone(&clk);
        let clk3 = Arc::clone(&clk);
        let err = ensure_front_door(&EnsureFrontDoorParams {
            paths: home.paths.clone(),
            launcher_pid: 42,
            ports: EnsureFrontDoorPorts {
                fs: fs.clone(),
                is_running: Arc::new(|pid| pid == 500 || pid == 700),
                now: Arc::new(move || clk2.load(Ordering::Relaxed)),
                sleep: Arc::new(move |_| {
                    clk3.fetch_add(15_000, Ordering::Relaxed);
                }),
                spawn_supervisor: Arc::new(|_| Ok(501)),
                verify_listener: Arc::new(|_| ListenerVerdict::Failed {
                    reason: "timeout".to_owned(),
                }),
                stop_supervisor: Arc::new(move |_| sig.store(true, Ordering::SeqCst)),
                request_handover: None,
                record_replacement: Arc::new(|_| {}),
                kill_supervisor: Arc::new(|_| {}),
                is_front_door_supervisor: Arc::new(|pid| pid == 500),
            },
            replace: None,
            session: None,
        })
        .unwrap_err();
        assert!(!signalled.load(Ordering::SeqCst));
        assert!(err.0.contains("1 live session(s) are using it"));

        // Requested restart_front_door against healthy door triggers handover and removes launcher session 42.
        let handed_over = Arc::new(AtomicBool::new(false));
        let ho = Arc::clone(&handed_over);
        let fs_ho = Arc::clone(&fs);
        let repl_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let rl = Arc::clone(&repl_lines);
        let handover_state_file = home.paths.frontdoor_state_file.clone();
        let res = restart_front_door(
            &home.paths,
            42,
            RequestedReplacementReason::RestartCommand,
            EnsureFrontDoorPorts {
                fs: fs.clone(),
                is_running: Arc::new(|pid| matches!(pid, 500 | 501 | 700)),
                now: Arc::new(|| 5000),
                sleep: Arc::new(|_| {}),
                spawn_supervisor: Arc::new(|_| Err("handover spawns successor".to_owned())),
                verify_listener: Arc::new(|_| ListenerVerdict::Ok),
                stop_supervisor: Arc::new(|_| {}),
                request_handover: Some(Arc::new(move |pid| {
                    assert_eq!(pid, 500);
                    ho.store(true, Ordering::SeqCst);
                    write_front_door_state(
                        fs_ho.as_ref(),
                        Path::new(&handover_state_file),
                        &FrontDoorState {
                            protocol: Some(FRONT_DOOR_PROTOCOL),
                            supervisor_pid: Some(501),
                            port: Some(18300),
                            connect_port: Some(18301),
                            ..FrontDoorState::default()
                        },
                    )
                    .unwrap();
                })),
                record_replacement: Arc::new(move |line| rl.lock().unwrap().push(line.to_owned())),
                kill_supervisor: Arc::new(|_| {}),
                is_front_door_supervisor: Arc::new(|pid| matches!(pid, 500 | 501)),
            },
        )
        .unwrap();
        assert_eq!(
            res,
            RestartFrontDoorResult::Restarted {
                previous_pid: 500,
                pid: 501,
            }
        );
        assert!(handed_over.load(Ordering::SeqCst));
        assert!(repl_lines.lock().unwrap()[0].contains("signal=SIGUSR2"));
        assert!(
            !Path::new(&home.paths.frontdoor_sessions_dir)
                .join("42.json")
                .exists()
        );
    }

    #[test]
    fn start_and_restart_report_already_running_and_not_running() {
        let home = TempHome::new("start-restart");
        let fs = Arc::new(RealDoorFs);
        let dummy_ports = || EnsureFrontDoorPorts {
            fs: fs.clone(),
            is_running: Arc::new(|_| false),
            now: Arc::new(|| 1),
            sleep: Arc::new(|_| {}),
            spawn_supervisor: Arc::new(|_| Err("unexpected".to_owned())),
            verify_listener: Arc::new(|_| ListenerVerdict::Ok),
            stop_supervisor: Arc::new(|_| {}),
            request_handover: None,
            record_replacement: Arc::new(|_| {}),
            kill_supervisor: Arc::new(|_| {}),
            is_front_door_supervisor: Arc::new(|_| false),
        };
        assert_eq!(
            restart_front_door(
                &home.paths,
                10,
                RequestedReplacementReason::RestartCommand,
                dummy_ports()
            )
            .unwrap(),
            RestartFrontDoorResult::NotRunning
        );

        write_front_door_state(
            fs.as_ref(),
            Path::new(&home.paths.frontdoor_state_file),
            &FrontDoorState {
                protocol: Some(FRONT_DOOR_PROTOCOL),
                supervisor_pid: Some(888),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        let mut ports = dummy_ports();
        ports.is_running = Arc::new(|pid| pid == 888);
        assert_eq!(
            start_front_door(&home.paths, 10, ports).unwrap(),
            StartFrontDoorResult::AlreadyRunning { pid: 888 }
        );
    }
}
