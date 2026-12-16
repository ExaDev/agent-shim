//! Launcher-side headroom daemon coordination: exclusive supervisor startup, allowlist gate, and session registration (`src/headroom/{ensure,earlierRelease}.ts`).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::doctor::{
    DaemonIdentity, EARLIER_RELEASE_ALLOWLIST, EarlierReleaseDaemon, daemon_identity,
    earlier_release_allowlist_hash, hash_allowlist_file, parse_allowlist_file,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::providers::list_providers;
use agent_shim_door::keepers::{
    HeadroomSessionRecord, HeadroomStateFiles, SpawnSupervisorFn, SupervisorStart,
    migrate_headroom_state, read_headroom_session, resolve_serving_headroom_state,
    start_supervisor_under_lock, write_headroom_session,
};
use agent_shim_door::provider_route::DoorConfigFs;
use agent_shim_door::state::{DoorFs, front_door_origin, read_front_door_state};
use agent_shim_host::parse_url;
use serde_json::Value;

/// Maximum time a launch waits for headroom to report ready or accept its upstreams.
pub const HEADROOM_START_TIMEOUT_MS: u64 = 120_000;

/// Poll interval while waiting for headroom state or allowlist readiness.
pub const HEADROOM_LAUNCHER_POLL_MS: u64 = 250;

/// Raised when headroom cannot be started or fails a fatal startup check; launches never silently bypass it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadroomStartError(pub String);

impl fmt::Display for HeadroomStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HeadroomStartError {}

/// Result returned by [`ensure_headroom`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsuredHeadroom {
    pub socket_path: String,
}

/// Side-effect ports injected into [`ensure_headroom`].
pub struct EnsureHeadroomPorts {
    pub fs: Arc<dyn DoorFs>,
    /// Zombie-aware liveness check.
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub sleep_ms: Arc<dyn Fn(u64) + Send + Sync>,
    /// Reads the command line for a PID (`ps`/procfs), used to distinguish earlier-release daemons.
    pub daemon_command_line: Arc<dyn Fn(u32) -> Option<String> + Send + Sync>,
    /// Spawns a detached `__headroom-supervisor` process and returns its PID.
    pub spawn_supervisor: SpawnSupervisorFn,
}

impl fmt::Debug for EnsureHeadroomPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnsureHeadroomPorts")
            .finish_non_exhaustive()
    }
}

/// Inputs to [`ensure_headroom`].
pub struct EnsureHeadroomParams<'a> {
    pub paths: &'a LayoutPaths,
    pub launcher_pid: u32,
    pub ports: &'a EnsureHeadroomPorts,
    pub required_upstreams: Option<&'a (dyn Fn() -> Vec<String> + Send + Sync)>,
}

/// Reads all valid provider definitions in `paths.providers_dir` using `fs`.
#[must_use]
pub fn read_all_provider_values(fs: Arc<dyn DoorFs>, paths: &LayoutPaths) -> Vec<Value> {
    let cfg_fs = DoorConfigFs(fs);
    list_providers(&cfg_fs, paths, &parse_url, &mut |_, _| {})
        .unwrap_or_default()
        .into_iter()
        .map(|entry| entry.provider)
        .collect()
}

/// Evaluates whether a running daemon was started by an earlier release without `--allowed-base-urls-file`,
/// and whether its recorded allowlist hash matches that release's formula for the current providers and front door.
#[must_use]
pub fn earlier_release_daemon(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    command_line: Option<&str>,
    socket_path: &str,
    recorded_hash: Option<&str>,
) -> Option<EarlierReleaseDaemon> {
    if daemon_identity(command_line, socket_path) != DaemonIdentity::EarlierRelease {
        return None;
    }
    let providers = read_all_provider_values(Arc::clone(&fs), paths);
    let door_origin = front_door_origin(
        read_front_door_state(fs.as_ref(), Path::new(&paths.frontdoor_state_file), false)
            .ok()
            .flatten()
            .as_ref(),
    );
    let expected = earlier_release_allowlist_hash(&providers, door_origin.as_deref());
    Some(EarlierReleaseDaemon {
        admits_serving_door: recorded_hash.is_some_and(|h| h == expected),
    })
}

fn daemon_admits(
    fs: &dyn DoorFs,
    allowlist_file: &str,
    recorded_hash: Option<&str>,
    required: &[String],
) -> bool {
    let Some(recorded) = recorded_hash else {
        return false;
    };
    let Ok(Some(content)) = fs.read_file_utf8(Path::new(allowlist_file)) else {
        return false;
    };
    let served = parse_allowlist_file(&content);
    recorded == hash_allowlist_file(&content)
        && required.iter().all(|upstream| served.contains(upstream))
}

fn awaiting_cause(daemon_pid: u32, identity: DaemonIdentity, allowlist_file: &str) -> String {
    match identity {
        DaemonIdentity::Unreadable => format!(
            "could not read the command line of the headroom daemon (pid {daemon_pid}), so whether it reads an allowlist file is unknown, and its allowlist was not recorded as admitting this launch's upstreams within {HEADROOM_START_TIMEOUT_MS}ms"
        ),
        DaemonIdentity::NotHeadroom => format!(
            "the headroom daemon pid {daemon_pid} the state records is no longer a headroom proxy on its socket, and no daemon was recorded as admitting this launch's upstreams within {HEADROOM_START_TIMEOUT_MS}ms"
        ),
        DaemonIdentity::ThisRelease | DaemonIdentity::EarlierRelease => format!(
            "the headroom supervisor has not written an allowlist admitting this launch's upstreams to {allowlist_file} within {HEADROOM_START_TIMEOUT_MS}ms"
        ),
    }
}

fn state_files_for(paths: &LayoutPaths) -> HeadroomStateFiles {
    HeadroomStateFiles {
        state_file: Path::new(&paths.headroom_state_file).to_path_buf(),
        legacy_state_file: Path::new(&paths.headroom_legacy_state_file).to_path_buf(),
    }
}

fn register_session(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    launcher_pid: u32,
    started_at: f64,
    supervisor_pid: u32,
) -> Result<(), HeadroomStartError> {
    let sessions_dir = Path::new(&paths.headroom_sessions_dir);
    if read_headroom_session(fs, sessions_dir, launcher_pid)
        .is_some_and(|s| s.supervisor_pid == supervisor_pid)
    {
        return Ok(());
    }
    write_headroom_session(
        fs,
        sessions_dir,
        &HeadroomSessionRecord {
            pid: launcher_pid,
            started_at,
            supervisor_pid,
        },
    )
    .map_err(|err| HeadroomStartError(format!("could not register headroom session: {err}")))
}

/// Ensures the headroom daemon is running and admits `required_upstreams`, then registers `launcher_pid`.
///
/// # Errors
///
/// Returns [`HeadroomStartError`] when startup or allowlist readiness fails or times out.
pub fn ensure_headroom(
    params: EnsureHeadroomParams<'_>,
) -> Result<EnsuredHeadroom, HeadroomStartError> {
    let paths = params.paths;
    let ports = params.ports;
    let fs = Arc::clone(&ports.fs);
    let mut deadline = (ports.now_ms)() + HEADROOM_START_TIMEOUT_MS as f64;
    let mut spawned_supervisor = false;
    let state_files = state_files_for(paths);

    if let Err(err) = migrate_headroom_state(fs.as_ref(), &state_files, ports.is_running.as_ref()) {
        return Err(HeadroomStartError(format!(
            "could not migrate headroom state: {err}"
        )));
    }

    // A running daemon's CLI arguments do not change, so read once per daemon PID per wait.
    let mut command_lines: HashMap<u32, Option<String>> = HashMap::new();

    loop {
        let mut awaiting: Option<(u32, DaemonIdentity)> = None;
        let state =
            resolve_serving_headroom_state(fs.as_ref(), &state_files, ports.is_running.as_ref())
                .map(|s| s.state);

        if let Some(ref st) = state
            && let Some(sup_pid) = st.supervisor_pid
            && (ports.is_running)(sup_pid)
        {
            if st.installing.is_some() {
                // Live supervisor installing headroom; bound waits from install completion.
                deadline = (ports.now_ms)() + HEADROOM_START_TIMEOUT_MS as f64;
            }
            if let (Some(sock), Some(hr_pid)) = (st.socket_path.as_deref(), st.headroom_pid)
                && (ports.is_running)(hr_pid)
            {
                let required = params.required_upstreams.map(|f| f());
                if required.as_deref().is_none_or(|req| {
                    daemon_admits(
                        fs.as_ref(),
                        &paths.headroom_allowlist_file,
                        st.allowlist_hash.as_deref(),
                        req,
                    )
                }) {
                    register_session(
                        fs.as_ref(),
                        paths,
                        params.launcher_pid,
                        (ports.now_ms)(),
                        sup_pid,
                    )?;
                    return Ok(EnsuredHeadroom {
                        socket_path: sock.to_owned(),
                    });
                }

                let command_line = command_lines
                    .entry(hr_pid)
                    .or_insert_with(|| (ports.daemon_command_line)(hr_pid))
                    .clone();
                if let Some(earlier) = earlier_release_daemon(
                    Arc::clone(&fs),
                    paths,
                    command_line.as_deref(),
                    sock,
                    st.allowlist_hash.as_deref(),
                ) {
                    if earlier.admits_serving_door {
                        register_session(
                            fs.as_ref(),
                            paths,
                            params.launcher_pid,
                            (ports.now_ms)(),
                            sup_pid,
                        )?;
                        return Ok(EnsuredHeadroom {
                            socket_path: sock.to_owned(),
                        });
                    }
                    return Err(HeadroomStartError(format!(
                        "the running headroom daemon (pid {hr_pid}) was {EARLIER_RELEASE_ALLOWLIST}, and its allowlist cannot be shown to admit the serving front door; launch with --no-headroom until then. Supervisor and daemon log: {}",
                        paths.headroom_log_path
                    )));
                }
                awaiting = Some((hr_pid, daemon_identity(command_line.as_deref(), sock)));
            }
            if let Some(ref err) = st.last_error {
                return Err(HeadroomStartError(format!(
                    "the headroom daemon reported a fatal error and is not serving: {err} (daemon log: {})",
                    paths.headroom_log_path
                )));
            }
        } else if !spawned_supervisor {
            let spawn_cb = Arc::clone(&ports.spawn_supervisor);
            let started = start_supervisor_under_lock(
                paths,
                params.launcher_pid,
                fs.as_ref(),
                &|| (ports.now_ms)(),
                ports.is_running.as_ref(),
                &|layout| spawn_cb(layout),
            )
            .map_err(|err| {
                HeadroomStartError(format!("could not start headroom supervisor: {err}"))
            })?;
            match started {
                SupervisorStart::Spawned => spawned_supervisor = true,
                SupervisorStart::ClearedStaleLock => continue,
                SupervisorStart::Held => {}
            }
        }

        if (ports.now_ms)() >= deadline {
            let last_error = state
                .as_ref()
                .and_then(|s| s.last_error.as_deref())
                .map_or_else(String::new, |err| format!(" (last error: {err})"));
            if let Some((daemon_pid, identity)) = awaiting {
                return Err(HeadroomStartError(format!(
                    "{}{last_error}, so the daemon would refuse every request this launch sends through it; launch with --no-headroom to bypass it. Supervisor and daemon log: {}",
                    awaiting_cause(daemon_pid, identity, &paths.headroom_allowlist_file),
                    paths.headroom_log_path
                )));
            }
            return Err(HeadroomStartError(format!(
                "the headroom daemon did not become ready within {HEADROOM_START_TIMEOUT_MS}ms{last_error}. Daemon log: {}",
                paths.headroom_log_path
            )));
        }
        (ports.sleep_ms)(HEADROOM_LAUNCHER_POLL_MS);
    }
}

/// Adapts a `Result<u32, String>` spawner into [`SpawnSupervisorFn`].
#[must_use]
pub fn wrap_io_spawner(
    f: impl Fn(&LayoutPaths) -> io::Result<u32> + Send + Sync + 'static,
) -> SpawnSupervisorFn {
    Arc::new(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shim_core::doctor::hash_allowlist;
    use agent_shim_door::keepers::{
        HeadroomStateRecord, write_allowlist_file, write_headroom_state,
    };
    use agent_shim_door::state::{FileFingerprint, FrontDoorState, write_front_door_state};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    use crate::headroom::supervisor::launch_required_upstreams;

    const SUPERVISOR_PID: u32 = 500;
    const OTHER_LAUNCHER_PID: u32 = 777;
    const HEADROOM_PID: u32 = 501;
    const DEAD_SUPERVISOR_PID: u32 = 999;

    #[derive(Default)]
    struct FakeDoorFs {
        files: Mutex<BTreeMap<String, String>>,
        dirs: Mutex<BTreeSet<String>>,
    }

    impl DoorFs for FakeDoorFs {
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
            let key = path.to_string_lossy().into_owned();
            let mut files = self.files.lock().expect("lock");
            if files.contains_key(&key) {
                return Ok(false);
            }
            files.insert(key, content.to_owned());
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
            let files = self.files.lock().expect("lock");
            let mut entries = BTreeSet::new();
            for key in files.keys() {
                if let Some(rest) = key.strip_prefix(&prefix)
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
            let mut files = self.files.lock().expect("lock");
            files.retain(|k, _| k != &target && !k.starts_with(&prefix));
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

    type OnSleepHook = Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>;

    struct World {
        paths: LayoutPaths,
        fs: Arc<FakeDoorFs>,
        clock: Arc<Mutex<f64>>,
        alive: Arc<Mutex<BTreeSet<u32>>>,
        zombies: Arc<Mutex<BTreeSet<u32>>>,
        spawns: Arc<Mutex<Vec<u32>>>,
        cmd_reads: Arc<Mutex<Vec<u32>>>,
        cmd_line: Arc<Mutex<Option<String>>>,
        on_sleep: OnSleepHook,
    }

    impl World {
        fn new(spawn_writes_ready: bool) -> Self {
            let paths = LayoutPaths::build("/home/testuser/.agent-shim");
            let socket_path = format!("{}/7.sock", paths.headroom_socket_dir);
            let fs = Arc::new(FakeDoorFs::default());
            let alive = Arc::new(Mutex::new(BTreeSet::from([
                SUPERVISOR_PID,
                HEADROOM_PID,
                std::process::id(),
            ])));
            let zombies = Arc::new(Mutex::new(BTreeSet::new()));
            let spawns = Arc::new(Mutex::new(Vec::new()));
            let cmd = format!(
                "python -m headroom.cli proxy --uds {socket_path} --allowed-base-urls-file {} --no-rate-limit",
                paths.headroom_allowlist_file
            );
            let _ = spawn_writes_ready;
            Self {
                paths,
                fs,
                clock: Arc::new(Mutex::new(0.0)),
                alive,
                zombies,
                spawns,
                cmd_reads: Arc::new(Mutex::new(Vec::new())),
                cmd_line: Arc::new(Mutex::new(Some(cmd))),
                on_sleep: Arc::new(Mutex::new(None)),
            }
        }

        fn socket_path(&self) -> String {
            format!("{}/7.sock", self.paths.headroom_socket_dir)
        }

        fn write_ready_state(&self, allowlist_hash: Option<&str>) {
            write_headroom_state(
                self.fs.as_ref(),
                Path::new(&self.paths.headroom_state_file),
                &HeadroomStateRecord {
                    supervisor_pid: Some(SUPERVISOR_PID),
                    headroom_pid: Some(HEADROOM_PID),
                    socket_path: Some(self.socket_path()),
                    version: Some("headroom 0.39.1".to_owned()),
                    allowlist_hash: allowlist_hash.map(str::to_owned),
                    ..HeadroomStateRecord::default()
                },
            )
            .unwrap();
        }

        fn ports(&self, spawn_writes_ready: bool) -> EnsureHeadroomPorts {
            let fs: Arc<dyn DoorFs> = self.fs.clone();
            let alive = Arc::clone(&self.alive);
            let zombies = Arc::clone(&self.zombies);
            let clock = Arc::clone(&self.clock);
            let on_sleep = Arc::clone(&self.on_sleep);
            let cmd_reads = Arc::clone(&self.cmd_reads);
            let cmd_line = Arc::clone(&self.cmd_line);
            let spawns = Arc::clone(&self.spawns);
            let fs_spawn = Arc::clone(&self.fs);
            let sock = self.socket_path();
            let state_file = self.paths.headroom_state_file.clone();
            EnsureHeadroomPorts {
                fs,
                is_running: Arc::new(move |pid| {
                    alive.lock().expect("lock").contains(&pid)
                        && !zombies.lock().expect("lock").contains(&pid)
                }),
                now_ms: {
                    let clock = Arc::clone(&clock);
                    Arc::new(move || *clock.lock().expect("lock"))
                },
                sleep_ms: Arc::new(move |ms| {
                    *clock.lock().expect("lock") += ms as f64;
                    if let Some(cb) = on_sleep.lock().expect("lock").as_mut() {
                        cb();
                    }
                }),
                daemon_command_line: Arc::new(move |pid| {
                    cmd_reads.lock().expect("lock").push(pid);
                    cmd_line.lock().expect("lock").clone()
                }),
                spawn_supervisor: Arc::new(move |_| {
                    spawns.lock().expect("lock").push(SUPERVISOR_PID);
                    if spawn_writes_ready {
                        write_headroom_state(
                            fs_spawn.as_ref(),
                            Path::new(&state_file),
                            &HeadroomStateRecord {
                                supervisor_pid: Some(SUPERVISOR_PID),
                                headroom_pid: Some(HEADROOM_PID),
                                socket_path: Some(sock.clone()),
                                version: Some("headroom 0.39.1".to_owned()),
                                ..HeadroomStateRecord::default()
                            },
                        )
                        .unwrap();
                    }
                    Ok(SUPERVISOR_PID)
                }),
            }
        }
    }

    #[test]
    fn waits_past_start_bound_while_installing_and_times_out_when_stuck() {
        let w = World::new(false);
        write_headroom_state(
            w.fs.as_ref(),
            Path::new(&w.paths.headroom_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(SUPERVISOR_PID),
                installing: Some(
                    "headroom-ai[proxy] @ git+https://example.test/headroom@abc".to_owned(),
                ),
                ..HeadroomStateRecord::default()
            },
        )
        .unwrap();
        let sleeps = Arc::new(Mutex::new(0usize));
        let sleeps_cb = Arc::clone(&sleeps);
        let fs_cb = Arc::clone(&w.fs);
        let sock = w.socket_path();
        let state_file = w.paths.headroom_state_file.clone();
        *w.on_sleep.lock().expect("lock") = Some(Box::new(move || {
            let mut n = sleeps_cb.lock().expect("lock");
            *n += 1;
            if *n == 700 {
                write_headroom_state(
                    fs_cb.as_ref(),
                    Path::new(&state_file),
                    &HeadroomStateRecord {
                        supervisor_pid: Some(SUPERVISOR_PID),
                        headroom_pid: Some(HEADROOM_PID),
                        socket_path: Some(sock.clone()),
                        version: Some("headroom 0.39.1".to_owned()),
                        ..HeadroomStateRecord::default()
                    },
                )
                .unwrap();
            }
        }));
        let ports = w.ports(false);
        let res = ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 43,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap();
        assert_eq!(res.socket_path, w.socket_path());
        assert_eq!(*sleeps.lock().expect("lock"), 700);

        let w2 = World::new(false);
        write_headroom_state(
            w2.fs.as_ref(),
            Path::new(&w2.paths.headroom_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(SUPERVISOR_PID),
                ..HeadroomStateRecord::default()
            },
        )
        .unwrap();
        let ports2 = w2.ports(false);
        let err = ensure_headroom(EnsureHeadroomParams {
            paths: &w2.paths,
            launcher_pid: 44,
            ports: &ports2,
            required_upstreams: None,
        })
        .unwrap_err();
        assert!(err.0.contains("did not become ready within"));
    }

    #[test]
    fn spawns_reuses_joins_legacy_replaces_dead_or_zombie_and_respects_locks() {
        // Fresh spawn + session registration.
        let w = World::new(true);
        let ports = w.ports(true);
        let res = ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 42,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap();
        assert_eq!(res.socket_path, w.socket_path());
        assert_eq!(w.spawns.lock().expect("lock").len(), 1);
        assert!(
            w.fs.read_file_utf8(Path::new(&format!(
                "{}/42.json",
                w.paths.headroom_sessions_dir
            )))
            .unwrap()
            .is_some()
        );

        // Legacy live state joined without migrating.
        let w = World::new(true);
        write_headroom_state(
            w.fs.as_ref(),
            Path::new(&w.paths.headroom_legacy_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(SUPERVISOR_PID),
                headroom_pid: Some(HEADROOM_PID),
                socket_path: Some(w.socket_path()),
                version: Some("headroom 0.39.1".to_owned()),
                ..HeadroomStateRecord::default()
            },
        )
        .unwrap();
        let ports = w.ports(true);
        let res = ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 45,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap();
        assert_eq!(res.socket_path, w.socket_path());
        assert!(w.spawns.lock().expect("lock").is_empty());
        assert!(
            w.fs.read_file_utf8(Path::new(&w.paths.headroom_state_file))
                .unwrap()
                .is_none()
        );

        // Zombie supervisor treated as dead and replaced.
        let w = World::new(true);
        write_headroom_state(
            w.fs.as_ref(),
            Path::new(&w.paths.headroom_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(DEAD_SUPERVISOR_PID),
                headroom_pid: Some(HEADROOM_PID),
                socket_path: Some(w.socket_path()),
                ..HeadroomStateRecord::default()
            },
        )
        .unwrap();
        w.alive.lock().expect("lock").insert(DEAD_SUPERVISOR_PID);
        w.zombies.lock().expect("lock").insert(DEAD_SUPERVISOR_PID);
        let ports = w.ports(true);
        ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 51,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap();
        assert_eq!(w.spawns.lock().expect("lock").len(), 1);

        // Live start lock held -> waits rather than spawning; dead start lock -> cleared and spawned.
        let w = World::new(true);
        w.fs.write_file_private(
            Path::new(&w.paths.headroom_lock_file),
            &format!(r#"{{"pid":{OTHER_LAUNCHER_PID},"at":0}}"#),
        )
        .unwrap();
        w.alive.lock().expect("lock").insert(OTHER_LAUNCHER_PID);
        let fs_cb = Arc::clone(&w.fs);
        let sock = w.socket_path();
        let state_file = w.paths.headroom_state_file.clone();
        *w.on_sleep.lock().expect("lock") = Some(Box::new(move || {
            write_headroom_state(
                fs_cb.as_ref(),
                Path::new(&state_file),
                &HeadroomStateRecord {
                    supervisor_pid: Some(SUPERVISOR_PID),
                    headroom_pid: Some(HEADROOM_PID),
                    socket_path: Some(sock.clone()),
                    ..HeadroomStateRecord::default()
                },
            )
            .unwrap();
        }));
        let ports = w.ports(true);
        ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 46,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap();
        assert!(w.spawns.lock().expect("lock").is_empty());

        let w = World::new(true);
        w.fs.write_file_private(
            Path::new(&w.paths.headroom_lock_file),
            &format!(r#"{{"pid":{OTHER_LAUNCHER_PID},"at":0}}"#),
        )
        .unwrap();
        let ports = w.ports(true);
        ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 47,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap();
        assert_eq!(w.spawns.lock().expect("lock").len(), 1);
    }

    #[test]
    fn allowlist_gate_and_earlier_release_and_fatal_error_behave_as_specified() {
        let old = vec!["http://127.0.0.1:50123".to_owned()];
        let current = vec!["http://127.0.0.1:50999".to_owned()];

        // Fatal error triggers immediately.
        let w = World::new(false);
        write_headroom_state(
            w.fs.as_ref(),
            Path::new(&w.paths.headroom_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(SUPERVISOR_PID),
                last_error: Some("boom".to_owned()),
                ..HeadroomStateRecord::default()
            },
        )
        .unwrap();
        let ports = w.ports(false);
        let err = ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 70,
            ports: &ports,
            required_upstreams: None,
        })
        .unwrap_err();
        assert!(
            err.0
                .starts_with("the headroom daemon reported a fatal error")
        );

        // Waits while stale and allows once updated, reading command line only once.
        let w = World::new(false);
        write_allowlist_file(
            w.fs.as_ref(),
            Path::new(&w.paths.headroom_allowlist_file),
            &old,
        )
        .unwrap();
        w.write_ready_state(Some(&hash_allowlist(&old)));
        let fs_cb = Arc::clone(&w.fs);
        let al_file = w.paths.headroom_allowlist_file.clone();
        let state_file = w.paths.headroom_state_file.clone();
        let sock = w.socket_path();
        let current_cb = current.clone();
        let count = Arc::new(Mutex::new(0usize));
        let count_cb = Arc::clone(&count);
        *w.on_sleep.lock().expect("lock") = Some(Box::new(move || {
            let mut n = count_cb.lock().expect("lock");
            *n += 1;
            if *n == 3 {
                write_allowlist_file(fs_cb.as_ref(), Path::new(&al_file), &current_cb).unwrap();
                write_headroom_state(
                    fs_cb.as_ref(),
                    Path::new(&state_file),
                    &HeadroomStateRecord {
                        supervisor_pid: Some(SUPERVISOR_PID),
                        headroom_pid: Some(HEADROOM_PID),
                        socket_path: Some(sock.clone()),
                        allowlist_hash: Some(hash_allowlist(&current_cb)),
                        ..HeadroomStateRecord::default()
                    },
                )
                .unwrap();
            }
        }));
        let ports = w.ports(false);
        ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 61,
            ports: &ports,
            required_upstreams: Some(&|| current.clone()),
        })
        .unwrap();
        assert_eq!(*w.cmd_reads.lock().expect("lock"), vec![HEADROOM_PID]);

        // Earlier-release daemon fails without sleeping when hash lags, succeeds when hash matches.
        let w = World::new(false);
        *w.cmd_line.lock().expect("lock") = Some(format!(
            "python -m headroom.cli proxy --uds {} --no-rate-limit",
            w.socket_path()
        ));
        w.write_ready_state(Some(&hash_allowlist(&old)));
        let ports = w.ports(false);
        let err = ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 62,
            ports: &ports,
            required_upstreams: Some(&|| current.clone()),
        })
        .unwrap_err();
        assert!(err.0.contains(EARLIER_RELEASE_ALLOWLIST));
        assert_eq!(*w.clock.lock().expect("lock"), 0.0);

        let w = World::new(false);
        *w.cmd_line.lock().expect("lock") = Some(format!(
            "python -m headroom.cli proxy --uds {} --no-rate-limit",
            w.socket_path()
        ));
        write_front_door_state(
            w.fs.as_ref(),
            Path::new(&w.paths.frontdoor_state_file),
            &FrontDoorState {
                direct_port: Some(50999),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        w.fs.mkdirp(Path::new(&w.paths.providers_dir)).unwrap();
        w.fs.write_file_private(
            Path::new(&format!("{}/z.json", w.paths.providers_dir)),
            r#"{"displayName":"GLM","baseUrl":"https://api.z.ai/api/anthropic","credential":{"sources":[{"env":"Z"}]}}"#,
        )
        .unwrap();
        let providers = read_all_provider_values(w.fs.clone(), &w.paths);
        let expected_legacy = earlier_release_allowlist_hash(&providers, Some(&current[0]));
        w.write_ready_state(Some(&expected_legacy));
        let ports = w.ports(false);
        let fs_req = w.fs.clone();
        let paths_req = w.paths.clone();
        ensure_headroom(EnsureHeadroomParams {
            paths: &w.paths,
            launcher_pid: 63,
            ports: &ports,
            required_upstreams: Some(&move || {
                launch_required_upstreams(fs_req.as_ref(), &paths_req)
            }),
        })
        .unwrap();
    }
}
