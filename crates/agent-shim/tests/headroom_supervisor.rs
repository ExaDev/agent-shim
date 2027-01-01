#![cfg(unix)]
//! Integration tests exercising real Unix domain sockets, file permissions (`0700`/`0600`),
//! live log rotation, `run_supervisor`, `ensure_headroom`, and `collect_headroom_status`.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_shim::headroom::commands::{
    HeadroomStatusProcesses, collect_headroom_status, format_headroom_status, ready_over_socket,
};
use agent_shim::headroom::ensure::{
    EnsureHeadroomParams, EnsureHeadroomPorts, ensure_headroom, wrap_io_spawner,
};
use agent_shim::headroom::log_rotation::{
    RealLogRotationFs, real_file_size, real_read_file_tail, rotate_log_if_over,
};
use agent_shim::headroom::settings::{HeadroomGlobalConfig, HeadroomSettings};
use agent_shim::headroom::supervisor::{
    HeadroomSupervisorConfig, RunSupervisorOptions, SupervisorPorts, launch_required_upstreams,
    resolve_supervisor_config, run_supervisor,
};
use agent_shim_core::doctor::HEADROOM_ALLOWLIST_FILE_FLAG;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::headroom_routing::{
    HeadroomSocketTrustPorts, RealHeadroomSocketTrust, SocketKind, SocketPathStat,
    UNIX_SOCKET_PATH_MAX_BYTES, headroom_socket_path, prepare_headroom_socket,
    prune_stale_headroom_sockets, verify_allowlist_file,
};
use agent_shim_door::keepers::read_headroom_state;
use agent_shim_door::real_port::real_is_process_running;
use agent_shim_door::state::{DoorFs, FrontDoorState, RealDoorFs, write_front_door_state};
use agent_shim_door::supervisor::FrontDoorLiveness;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::oneshot;

struct TempRoot {
    dir: PathBuf,
    paths: LayoutPaths,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        static MADE: AtomicU64 = AtomicU64::new(0);
        // Under `/tmp` by its real name, not the default temp directory: macOS puts that so deep that the socket path under it is longer than a unix socket path can be.
        let base = std::fs::canonicalize("/tmp").expect("resolve /tmp");
        let dir = base.join(format!(
            "as-hr-{tag}-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp root");
        let paths = LayoutPaths::build(&dir.to_string_lossy());
        Self { dir, paths }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Delegates to `RealHeadroomSocketTrust` inside `root` while treating ancestor dirs up to `/` as
/// `0700` owned by the current user so CI tests under shared `/tmp` can exercise real socket/dir permissions.
struct IsolatedRootTrust {
    root: PathBuf,
}

impl HeadroomSocketTrustPorts for IsolatedRootTrust {
    fn platform(&self) -> &str {
        RealHeadroomSocketTrust.platform()
    }

    fn current_uid(&self) -> u32 {
        RealHeadroomSocketTrust.current_uid()
    }

    fn lstat(&self, target: &Path) -> Option<SocketPathStat> {
        if target.starts_with(&self.root) && target != self.root {
            return RealHeadroomSocketTrust.lstat(target);
        }
        Some(SocketPathStat {
            kind: SocketKind::Dir,
            uid: self.current_uid(),
            mode: 0o700,
        })
    }

    fn readlink(&self, target: &Path) -> Option<PathBuf> {
        RealHeadroomSocketTrust.readlink(target)
    }
}

async fn spawn_uds_ready_server(
    socket_path: &Path,
    status_line: &'static str,
) -> oneshot::Sender<()> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).expect("create socket parent");
    }
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).expect("bind uds readyz server");
    let (tx, mut rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf).await;
                        let resp = format!("{status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });
    tx
}

#[tokio::test]
async fn ready_over_socket_probes_real_unix_domain_sockets() {
    let temp = TempRoot::new("readyz");
    let missing = temp.dir.join("missing.sock");
    assert!(!ready_over_socket(&missing).await);

    let ok_sock = temp.dir.join("ok.sock");
    let tx_ok = spawn_uds_ready_server(&ok_sock, "HTTP/1.1 200 OK").await;
    assert!(ready_over_socket(&ok_sock).await);
    let _ = tx_ok.send(());

    let fail_sock = temp.dir.join("fail.sock");
    let tx_fail = spawn_uds_ready_server(&fail_sock, "HTTP/1.1 503 Service Unavailable").await;
    assert!(!ready_over_socket(&fail_sock).await);
    let _ = tx_fail.send(());
}

#[test]
fn real_socket_trust_refuses_tmp_rooted_allowlist_as_unrepairable() {
    let temp = TempRoot::new("tmp-refusal");
    RealDoorFs
        .mkdir_private(Path::new(&temp.paths.headroom_socket_dir))
        .unwrap();
    RealDoorFs
        .write_file_private(
            Path::new(&temp.paths.headroom_allowlist_file),
            "http://127.0.0.1:50000\n",
        )
        .unwrap();
    let problem = verify_allowlist_file(
        Path::new(&temp.paths.headroom_allowlist_file),
        &RealHeadroomSocketTrust,
    );
    let p = problem.expect("shared /tmp should make allowlist unrepairable");
    assert!(!p.repairable);
}

#[test]
fn a_state_root_too_long_for_a_socket_address_gets_a_short_owner_only_socket() {
    let temp = TempRoot::new("long-root");
    let paths = LayoutPaths::build(&temp.dir.join("d".repeat(120)).to_string_lossy());
    let pid = std::process::id();

    let target = prepare_headroom_socket(&RealDoorFs, &RealHeadroomSocketTrust, &paths, pid);
    let socket = PathBuf::from(target.socket_path().expect("a socket, not a refusal"));
    let short_dir = socket.parent().expect("a directory").to_path_buf();
    assert!(socket.as_os_str().len() <= UNIX_SOCKET_PATH_MAX_BYTES);
    assert!(!socket.starts_with(&temp.dir));
    for directory in [&short_dir, &PathBuf::from(&paths.headroom_socket_dir)] {
        let mode = std::fs::metadata(directory).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", directory.display());
    }

    // A socket a dead generation left behind is pruned from the short directory, and this one's is kept.
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind the short socket");
    let stale = short_dir.join("1.sock");
    std::fs::write(&stale, "").unwrap();
    prune_stale_headroom_sockets(&RealDoorFs, &paths, &socket, &|candidate| candidate == pid);
    assert!(!stale.exists());
    assert!(socket.exists());

    let _ = std::fs::remove_dir_all(short_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_supervisor_uds_ensure_status_and_rotation_work_end_to_end() {
    let temp = TempRoot::new("e2e");
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    write_front_door_state(
        fs.as_ref(),
        Path::new(&temp.paths.frontdoor_state_file),
        &FrontDoorState {
            direct_port: Some(50123),
            ..FrontDoorState::default()
        },
    )
    .unwrap();

    // Seed an oversized daemon log so tick 1 exercises real copy-and-truncate rotation.
    std::fs::create_dir_all(&temp.paths.logs_dir).unwrap();
    std::fs::write(
        &temp.paths.headroom_log_path,
        "prior-daemon-line-over-cap\n",
    )
    .unwrap();

    let fake_daemon_pid = 999_001u32;
    let fake_launcher_pid = std::process::id();
    let own_pid = 999_000u32;
    let fake_cmd = format!(
        "python -m headroom.cli proxy --uds {} {HEADROOM_ALLOWLIST_FILE_FLAG} {} --no-rate-limit",
        headroom_socket_path(&temp.paths, own_pid).display(),
        temp.paths.headroom_allowlist_file
    );

    let daemon_alive = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let spawn_ready_tx = Arc::clone(&server_stop);
    let daemon_alive_spawn = Arc::clone(&daemon_alive);
    let daemon_alive_run = Arc::clone(&daemon_alive);

    let paths_sup = temp.paths.clone();
    let root_dir = temp.dir.clone();
    let ports = SupervisorPorts {
        fs: Arc::clone(&fs),
        paths: paths_sup.clone(),
        own_pid,
        now_ms: Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
        }),
        sleep_ms: Arc::new(|_| Box::pin(tokio::time::sleep(Duration::from_millis(25)))),
        is_running: Arc::new(move |pid| {
            pid == own_pid
                || (pid == fake_daemon_pid && daemon_alive_run.load(Ordering::SeqCst))
                || (pid == fake_launcher_pid && real_is_process_running(pid))
        }),
        front_door_liveness: Arc::new(|pids| FrontDoorLiveness {
            doors: pids.iter().copied().collect(),
            unknown: BTreeMap::new(),
        }),
        daemon_log_size: {
            let log = temp.paths.headroom_log_path.clone();
            Arc::new(move || real_file_size(Path::new(&log)).map_err(|e| e.to_string()))
        },
        read_daemon_log_tail: {
            let log = temp.paths.headroom_log_path.clone();
            Arc::new(move |from, max| {
                real_read_file_tail(Path::new(&log), from, max).map_err(|e| e.to_string())
            })
        },
        rotate_daemon_log: {
            let log = temp.paths.headroom_log_path.clone();
            Arc::new(move |_| {
                rotate_log_if_over(
                    &RealLogRotationFs,
                    Path::new(&log),
                    agent_shim::headroom::log_rotation::LogRotationLimits {
                        max_bytes: 10,
                        kept_generations: 2,
                    },
                )
                .map_err(|e| e.to_string())
            })
        },
        daemon_command_line: {
            let cmd = fake_cmd.clone();
            Arc::new(move |pid| (pid == fake_daemon_pid).then(|| cmd.clone()))
        },
        socket_trust: Arc::new(IsolatedRootTrust { root: root_dir }),
        spawn_headroom: Arc::new(move |sock_path, _al_file, _settings| {
            daemon_alive_spawn.store(true, Ordering::SeqCst);
            let sock = PathBuf::from(sock_path);
            let tx_slot = Arc::clone(&spawn_ready_tx);
            tokio::spawn(async move {
                let tx = spawn_uds_ready_server(&sock, "HTTP/1.1 200 OK").await;
                *tx_slot.lock().expect("lock") = Some(tx);
            });
            Ok(fake_daemon_pid)
        }),
        read_config: Arc::new(|| Ok(resolve_supervisor_config(&HeadroomGlobalConfig::default()))),
        stop_process: {
            let alive = Arc::clone(&daemon_alive);
            Arc::new(move |_| {
                alive.store(false, Ordering::SeqCst);
            })
        },
        ready: Arc::new(|sock| Box::pin(async move { ready_over_socket(Path::new(&sock)).await })),
        install: Arc::new(|_| agent_shim::headroom::supervisor::InstallResult {
            ok: true,
            error: None,
        }),
        headroom_version: Arc::new(|| Some("headroom 0.39.1".to_owned())),
        installed_commit: Arc::new(|| Some("77d2522aff4b2f6772980511af811a755602dc02".to_owned())),
        log: Arc::new(|_| {}),
    };

    let cfg = HeadroomSupervisorConfig {
        source: agent_shim::headroom::HEADROOM_DEFAULT_SOURCE.to_owned(),
        idle_shutdown_minutes: 60,
        settings: HeadroomSettings::default(),
    };
    let sup_task = tokio::spawn(run_supervisor(
        cfg,
        ports,
        RunSupervisorOptions {
            tick_limit: Some(15),
        },
    ));

    // Run blocking `ensure_headroom` on a blocking worker while the supervisor comes up and binds the UDS socket.
    let paths_ensure = temp.paths.clone();
    let fs_ensure = Arc::clone(&fs);
    let alive_ensure = Arc::clone(&daemon_alive);
    let cmd_ensure = fake_cmd.clone();
    let ensured = tokio::task::spawn_blocking(move || {
        let ensure_ports = EnsureHeadroomPorts {
            fs: Arc::clone(&fs_ensure),
            is_running: Arc::new(move |pid| {
                pid == own_pid
                    || (pid == fake_daemon_pid && alive_ensure.load(Ordering::SeqCst))
                    || (pid == fake_launcher_pid && real_is_process_running(pid))
            }),
            now_ms: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
            }),
            sleep_ms: Arc::new(|_| std::thread::sleep(Duration::from_millis(20))),
            daemon_command_line: Arc::new(move |pid| {
                (pid == fake_daemon_pid).then(|| cmd_ensure.clone())
            }),
            spawn_supervisor: wrap_io_spawner(move |_| Ok(own_pid)),
        };
        let req_fs = Arc::clone(&fs_ensure);
        let req_paths = paths_ensure.clone();
        ensure_headroom(EnsureHeadroomParams {
            paths: &paths_ensure,
            launcher_pid: fake_launcher_pid,
            ports: &ensure_ports,
            required_upstreams: Some(&move || {
                launch_required_upstreams(req_fs.as_ref(), &req_paths)
            }),
        })
    })
    .await
    .expect("join ensure")
    .expect("ensure headroom succeeded");

    assert_eq!(
        ensured.socket_path,
        headroom_socket_path(&temp.paths, own_pid).to_string_lossy()
    );

    // Check real file/directory owner-only modes (0o700 / 0o600).
    let dir_mode = std::fs::metadata(&temp.paths.headroom_socket_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let al_mode = std::fs::metadata(&temp.paths.headroom_allowlist_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(al_mode, 0o600);

    // Verify rotated generation `.1` exists from tick 1 rotation.
    assert_eq!(
        std::fs::read_to_string(format!("{}.1", temp.paths.headroom_log_path)).unwrap(),
        "prior-daemon-line-over-cap\n"
    );

    // Check read-only `collect_headroom_status` against live on-disk state.
    let trust = IsolatedRootTrust {
        root: temp.dir.clone(),
    };
    let status = collect_headroom_status(
        Arc::clone(&fs),
        &temp.paths,
        &HeadroomStatusProcesses {
            is_running: &|pid| {
                pid == own_pid
                    || (pid == fake_daemon_pid && daemon_alive.load(Ordering::SeqCst))
                    || (pid == fake_launcher_pid && real_is_process_running(pid))
            },
            command_line: &|pid| (pid == fake_daemon_pid).then(|| fake_cmd.clone()),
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
    assert_eq!(status.allowlist, vec!["http://127.0.0.1:50123"]);
    assert_eq!(status.allowlist_drift, None);
    let formatted = format_headroom_status(&status);
    assert!(formatted[0].contains("(alive)"));
    assert!(formatted[2].starts_with("allowlist: http://127.0.0.1:50123"));

    let exit_code = sup_task.await.expect("supervisor task");
    assert_eq!(
        exit_code,
        agent_shim::headroom::supervisor::HEADROOM_SUPERVISOR_STILL_RUNNING
    );
    assert!(read_headroom_state(fs.as_ref(), Path::new(&temp.paths.headroom_state_file)).is_some());

    if let Some(tx) = server_stop.lock().expect("lock").take() {
        let _ = tx.send(());
    }
}
