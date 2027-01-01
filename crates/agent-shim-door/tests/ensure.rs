//! What a launcher does about the front door it finds: join it, wait for it, replace it or refuse, over real files with a process table and a clock of the test's own.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::ensure::{
    EnsureFrontDoorParams, EnsureFrontDoorPorts, EnsuredFrontDoor, FRONTDOOR_START_TIMEOUT_MS,
    FrontDoorStartError, RestartFrontDoorResult, StartFrontDoorResult, ensure_front_door,
    restart_front_door, start_front_door,
};
use agent_shim_door::replacement::RequestedReplacementReason;
use agent_shim_door::state::{
    DoorFs, FRONT_DOOR_HANDOVER_PROTOCOL, FRONT_DOOR_PROTOCOL, FileFingerprint, FrontDoorSession,
    FrontDoorState, RealDoorFs, write_front_door_session, write_front_door_state,
};
use agent_shim_net::probe::ListenerVerdict;

const DOOR: u32 = 500;
const REPLACEMENT: u32 = 501;
const SUCCESSOR: u32 = 502;
const OTHER_DOOR: u32 = 888;
const DEAD: u32 = 999;
const LAUNCHER: u32 = 42;
const OTHER_LAUNCHER: u32 = 777;
const PORT: u16 = 4100;
const CONNECT_PORT: u16 = 4200;
const REPLACEMENT_PORT: u16 = 4101;
/// A port held by something that cannot present agent-shim's certificate.
const HOSTILE_PORT: u16 = 4666;
/// Probes a busy door misses before it answers: more than one round of the launcher's probes.
const MISSED_PROBES: u64 = 7;
const NEVER: u64 = u64::MAX;

/// How a door process takes being told to stop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OnStop {
    Exits,
    Ignores,
    Survives,
    Drains,
}

/// How a door process takes being asked to hand its listeners over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OnHandover {
    Ignores,
    HandsOver,
    Fails,
}

type SleepHook = Box<dyn Fn(&World, u64) + Send + Sync>;

struct World {
    root: PathBuf,
    paths: LayoutPaths,
    clock: AtomicU64,
    sleeps: AtomicU64,
    on_sleep: Mutex<Option<SleepHook>>,
    alive: Mutex<HashSet<u32>>,
    authentic: Mutex<HashSet<u16>>,
    own: Mutex<HashSet<u32>>,
    missed_probes: AtomicU64,
    /// A replacement always answers, whatever the door it replaced did.
    answers_once_spawned: AtomicBool,
    spawned: (u32, u16),
    spawn_is_ready: bool,
    on_stop: Mutex<OnStop>,
    on_handover: Mutex<OnHandover>,
    probed: Mutex<Vec<u16>>,
    spawns: Mutex<Vec<u32>>,
    events: Mutex<Vec<String>>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl World {
    fn new(spawned: (u32, u16), spawn_is_ready: bool) -> Arc<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-ensure-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Arc::new(Self {
            paths: LayoutPaths::build(&root.to_string_lossy()),
            root,
            clock: AtomicU64::new(0),
            sleeps: AtomicU64::new(0),
            on_sleep: Mutex::new(None),
            alive: Mutex::new(HashSet::from([DOOR, OTHER_LAUNCHER])),
            authentic: Mutex::new(HashSet::from([PORT])),
            own: Mutex::new(HashSet::new()),
            missed_probes: AtomicU64::new(0),
            answers_once_spawned: AtomicBool::new(false),
            spawned,
            spawn_is_ready,
            on_stop: Mutex::new(OnStop::Exits),
            on_handover: Mutex::new(OnHandover::Ignores),
            probed: Mutex::default(),
            spawns: Mutex::default(),
            events: Mutex::default(),
        })
    }

    /// A door that serves, and would be replaced on the same port.
    fn serving() -> Arc<Self> {
        let world = Self::new((REPLACEMENT, PORT), true);
        world.ready(PORT, DOOR, Some(FRONT_DOOR_PROTOCOL));
        world
    }

    /// A door confirmed as this tool's that has stopped answering.
    fn wedged() -> Arc<Self> {
        let world = Self::serving();
        world.own.lock().unwrap().insert(DOOR);
        world.missed_probes.store(NEVER, Ordering::Relaxed);
        world.answers_once_spawned.store(true, Ordering::Relaxed);
        world
    }

    /// A door confirmed as this tool's that can be asked to hand its listeners over.
    fn handover(on_handover: OnHandover) -> Arc<Self> {
        let world = Self::serving();
        world.own.lock().unwrap().insert(DOOR);
        *world.on_handover.lock().unwrap() = on_handover;
        world
    }

    /// A recorded door whose listener is not agent-shim's, with the replacement on another port.
    fn beside_a_stranger(protocol: Option<u64>) -> Arc<Self> {
        let world = Self::new((REPLACEMENT, REPLACEMENT_PORT), true);
        world.authentic.lock().unwrap().insert(REPLACEMENT_PORT);
        world.ready(HOSTILE_PORT, DOOR, protocol);
        world
    }

    fn write_state(&self, state: &FrontDoorState) {
        let file = Path::new(&self.paths.frontdoor_state_file);
        write_front_door_state(&RealDoorFs, file, state).unwrap();
    }

    fn ready(&self, port: u16, pid: u32, protocol: Option<u64>) {
        self.write_state(&FrontDoorState {
            protocol,
            supervisor_pid: Some(pid),
            port: Some(port),
            last_port: Some(port),
            connect_port: Some(CONNECT_PORT),
            last_connect_port: Some(CONNECT_PORT),
            ..FrontDoorState::default()
        });
    }

    /// The state a door leaves once it has given its addresses up.
    fn released(&self) {
        self.write_state(&FrontDoorState {
            last_port: Some(PORT),
            last_connect_port: Some(CONNECT_PORT),
            ..FrontDoorState::default()
        });
    }

    fn register(&self, pid: u32, supervisor_pid: Option<u32>) {
        let session = FrontDoorSession {
            pid,
            started_at: 0,
            token: "test-capability".to_owned(),
            supervisor_pid,
            session_id: None,
            identity: None,
            models: None,
            config_dir: None,
            claude_version: None,
        };
        let dir = Path::new(&self.paths.frontdoor_sessions_dir);
        write_front_door_session(&RealDoorFs, dir, &session).unwrap();
    }

    fn lock_held_by(&self, pid: u32) {
        std::fs::create_dir_all(&self.paths.frontdoor_dir).unwrap();
        let lock = format!("{{\"pid\":{pid},\"at\":0}}\n");
        std::fs::write(&self.paths.frontdoor_lock_file, lock).unwrap();
    }

    fn token(&self, pid: u32) -> Option<String> {
        let file = Path::new(&self.paths.frontdoor_sessions_dir).join(format!("{pid}.json"));
        let text = std::fs::read_to_string(file).ok()?;
        let record: serde_json::Value = serde_json::from_str(&text).unwrap();
        Some(record["token"].as_str().unwrap().to_owned())
    }

    fn on_sleep(&self, hook: impl Fn(&Self, u64) + Send + Sync + 'static) {
        *self.on_sleep.lock().unwrap() = Some(Box::new(hook));
    }

    fn ports(self: &Arc<Self>) -> EnsureFrontDoorPorts {
        self.ports_over(Arc::new(RealDoorFs))
    }

    fn ports_over(self: &Arc<Self>, fs: Arc<dyn DoorFs>) -> EnsureFrontDoorPorts {
        let w = || Arc::clone(self);
        let (running, now, sleep, spawn, verify) = (w(), w(), w(), w(), w());
        let (stop, hand, record, kill, own) = (w(), w(), w(), w(), w());
        EnsureFrontDoorPorts {
            fs,
            is_running: Arc::new(move |pid| running.alive.lock().unwrap().contains(&pid)),
            now: Arc::new(move || now.clock.load(Ordering::Relaxed)),
            sleep: Arc::new(move |ms| {
                sleep.clock.fetch_add(ms, Ordering::Relaxed);
                let count = sleep.sleeps.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(hook) = sleep.on_sleep.lock().unwrap().as_ref() {
                    hook(&sleep, count);
                }
            }),
            spawn_supervisor: Arc::new(move |_| {
                let (pid, port) = spawn.spawned;
                spawn.spawns.lock().unwrap().push(pid);
                spawn.alive.lock().unwrap().insert(pid);
                if spawn.spawn_is_ready {
                    spawn.ready(port, pid, Some(FRONT_DOOR_PROTOCOL));
                }
                Ok(pid)
            }),
            verify_listener: Arc::new(move |port| verify.verify(port)),
            stop_supervisor: Arc::new(move |pid| stop.signal("SIGTERM", pid)),
            request_handover: Some(Arc::new(move |pid| hand.signal("SIGUSR2", pid))),
            record_replacement: Arc::new(move |line| {
                record.events.lock().unwrap().push(format!("log {line}"));
            }),
            kill_supervisor: Arc::new(move |pid| kill.signal("SIGKILL", pid)),
            is_front_door_supervisor: Arc::new(move |pid| own.own.lock().unwrap().contains(&pid)),
        }
    }

    fn signal(&self, name: &str, pid: u32) {
        self.events.lock().unwrap().push(format!("{name} {pid}"));
        let on_stop = *self.on_stop.lock().unwrap();
        match (name, on_stop, *self.on_handover.lock().unwrap()) {
            ("SIGUSR2", _, OnHandover::HandsOver) => {
                self.alive.lock().unwrap().insert(SUCCESSOR);
                self.ready(PORT, SUCCESSOR, Some(FRONT_DOOR_PROTOCOL));
            }
            ("SIGUSR2", _, OnHandover::Fails) | ("SIGTERM", OnStop::Drains, _) => self.released(),
            ("SIGUSR2", _, OnHandover::Ignores)
            | ("SIGTERM", OnStop::Ignores, _)
            | (_, OnStop::Survives, _) => {}
            _ => {
                self.alive.lock().unwrap().remove(&pid);
            }
        }
    }

    fn verify(&self, port: u16) -> ListenerVerdict {
        self.probed.lock().unwrap().push(port);
        let failed = |reason: &str| ListenerVerdict::Failed {
            reason: reason.to_owned(),
        };
        if self.answers_once_spawned.load(Ordering::Relaxed) && !self.spawns().is_empty() {
            return ListenerVerdict::Ok;
        }
        if !self.authentic.lock().unwrap().contains(&port) {
            return failed("self-signed certificate in certificate chain");
        }
        let missed = self.missed_probes.load(Ordering::Relaxed);
        if missed > 0 {
            self.missed_probes.store(missed - 1, Ordering::Relaxed);
            return failed("the probe did not finish within the deadline");
        }
        ListenerVerdict::Ok
    }

    fn ensure(self: &Arc<Self>) -> Result<EnsuredFrontDoor, FrontDoorStartError> {
        self.ensure_as(LAUNCHER, None, self.ports())
    }

    fn ensure_as(
        &self,
        launcher_pid: u32,
        replace: Option<RequestedReplacementReason>,
        ports: EnsureFrontDoorPorts,
    ) -> Result<EnsuredFrontDoor, FrontDoorStartError> {
        ensure_front_door(&EnsureFrontDoorParams {
            paths: self.paths.clone(),
            launcher_pid,
            ports,
            replace,
            session: None,
        })
    }

    fn restart(self: &Arc<Self>) -> RestartFrontDoorResult {
        self.restart_as(LAUNCHER, RequestedReplacementReason::RestartCommand)
    }

    fn restart_as(
        self: &Arc<Self>,
        pid: u32,
        reason: RequestedReplacementReason,
    ) -> RestartFrontDoorResult {
        restart_front_door(&self.paths, pid, reason, self.ports()).unwrap()
    }

    fn spawns(&self) -> Vec<u32> {
        self.spawns.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn signals(&self) -> Vec<String> {
        let mut events = self.events();
        events.retain(|event| !event.starts_with("log"));
        events
    }

    fn slept(&self) -> u64 {
        self.sleeps.load(Ordering::Relaxed)
    }
}

fn restarted(pid: u32) -> RestartFrontDoorResult {
    RestartFrontDoorResult::Restarted {
        previous_pid: DOOR,
        pid,
    }
}

fn replacement_line(reason: &str, signal: &str, door_protocol: u64, live: usize) -> String {
    format!(
        "log launcher {LAUNCHER}: replacing front door; reason={reason} signal={signal} door={DOOR} doorProtocol={door_protocol} launcherProtocol={FRONT_DOOR_PROTOCOL} liveSessions={live}"
    )
}

// Joining, starting and waiting.

#[test]
fn a_launch_joins_the_door_that_serves_after_authenticating_its_listener_once() {
    let world = World::serving();
    world.register(OTHER_LAUNCHER, None);
    let ensured = world.ensure().unwrap();
    assert_eq!(
        (ensured.port, ensured.connect_port, ensured.supervisor_pid),
        (PORT, CONNECT_PORT, DOOR)
    );
    assert_eq!(world.token(LAUNCHER), Some(ensured.token));
    assert!(world.token(OTHER_LAUNCHER).is_some());
    assert_eq!(*world.probed.lock().unwrap(), [PORT]);
    assert!(world.spawns().is_empty());
    assert!(world.events().is_empty());
}

#[test]
fn a_launch_starts_the_door_when_none_serves_or_the_recorded_one_is_dead() {
    for recorded in [None, Some(DEAD)] {
        let world = World::new((DOOR, PORT), true);
        if let Some(pid) = recorded {
            world.ready(PORT, pid, None);
        }
        let ensured = world.ensure().unwrap();
        assert_eq!((ensured.port, ensured.connect_port), (PORT, CONNECT_PORT));
        assert_eq!(ensured.token.len(), 36);
        assert_eq!(world.token(LAUNCHER), Some(ensured.token));
        assert_eq!(world.spawns(), [DOOR]);
    }
}

#[test]
fn a_launch_waits_for_the_door_it_started_to_say_it_is_ready() {
    let world = World::new((DOOR, PORT), false);
    world.on_sleep(|world, count| {
        if count == 2 {
            world.ready(PORT, DOOR, Some(FRONT_DOOR_PROTOCOL));
        }
    });
    assert_eq!(world.ensure().unwrap().port, PORT);
    assert!(world.slept() >= 2);
    assert_eq!(world.spawns(), [DOOR]);
}

#[test]
fn a_launch_waits_on_a_living_launchers_start_lock_and_takes_over_a_dead_ones() {
    let waits = World::new((DOOR, PORT), false);
    waits.lock_held_by(OTHER_LAUNCHER);
    waits.on_sleep(|world, count| {
        if count == 2 {
            world.ready(PORT, DOOR, Some(FRONT_DOOR_PROTOCOL));
        }
    });
    assert_eq!(waits.ensure().unwrap().port, PORT);
    assert!(waits.spawns().is_empty());

    let takes_over = World::new((DOOR, PORT), true);
    takes_over.lock_held_by(DEAD);
    assert_eq!(takes_over.ensure().unwrap().port, PORT);
    assert_eq!(takes_over.spawns(), [DOOR]);
}

#[test]
fn a_door_that_recorded_a_fatal_error_is_refused_at_once() {
    let world = World::new((REPLACEMENT, PORT), true);
    world.write_state(&FrontDoorState {
        supervisor_pid: Some(DOOR),
        last_port: Some(PORT),
        last_error: Some("gave up".to_owned()),
        ..FrontDoorState::default()
    });
    let refused = world.ensure().unwrap_err().0;
    assert!(
        refused.starts_with("the front door reported a fatal error and is not serving: gave up"),
        "{refused}"
    );
    assert_eq!(world.slept(), 0);
}

#[test]
fn a_door_that_never_becomes_ready_times_out_naming_the_daemon_log() {
    let world = World::new((DOOR, PORT), false);
    let refused = world.ensure().unwrap_err().0;
    let log = &world.paths.frontdoor_log_path;
    assert!(refused.contains(log), "{refused}");
    assert!(world.clock.load(Ordering::Relaxed) >= FRONTDOOR_START_TIMEOUT_MS);
}

/// A front-door directory nothing can be created in, as on a full disk.
struct FullDisk {
    directory_exists: bool,
    lists_sessions: bool,
    reads: AtomicU64,
}

fn disk_full<T>() -> io::Result<T> {
    Err(io::Error::from(io::ErrorKind::StorageFull))
}

impl DoorFs for FullDisk {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        let reads = self.reads.fetch_add(1, Ordering::Relaxed);
        assert!(reads < 1000, "the launcher asks again without end");
        RealDoorFs.read_file_utf8(path)
    }
    fn write_file_private(&self, _: &Path, _: &str) -> io::Result<()> {
        disk_full()
    }
    fn write_file_exclusive(&self, _: &Path, _: &str) -> io::Result<bool> {
        disk_full()
    }
    fn mkdirp(&self, dir: &Path) -> io::Result<()> {
        if self.directory_exists {
            RealDoorFs.mkdirp(dir)
        } else {
            disk_full()
        }
    }
    fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
        RealDoorFs.mkdir_private(dir)
    }
    fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
        if self.lists_sessions {
            RealDoorFs.readdir(dir)
        } else {
            Err(io::Error::from_raw_os_error(24))
        }
    }
    fn remove_recursive(&self, path: &Path) -> io::Result<()> {
        RealDoorFs.remove_recursive(path)
    }
    fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
        RealDoorFs.lstat_fingerprint(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        RealDoorFs.is_dir(path)
    }
}

#[test]
fn a_launch_that_cannot_take_the_start_lock_says_so_instead_of_trying_for_ever() {
    for directory_exists in [true, false] {
        let world = World::new((DOOR, PORT), true);
        let fs = Arc::new(FullDisk {
            directory_exists,
            lists_sessions: true,
            reads: AtomicU64::new(0),
        });
        let refused = world.ensure_as(LAUNCHER, None, world.ports_over(fs));
        let refused = refused.unwrap_err().0;
        assert!(refused.contains("could not be started"), "{refused}");
        assert!(world.spawns().is_empty());
    }
}

// Which door is joined and which is replaced.

#[test]
fn a_door_is_not_stopped_when_the_sessions_it_serves_cannot_be_listed() {
    let world = World::wedged();
    world.register(OTHER_LAUNCHER, Some(DOOR));
    let fs = Arc::new(FullDisk {
        directory_exists: true,
        lists_sessions: false,
        reads: AtomicU64::new(0),
    });
    let refused = world.ensure_as(LAUNCHER, None, world.ports_over(fs));
    let refused = refused.unwrap_err().0;
    assert!(refused.contains("could not list the sessions"), "{refused}");
    assert!(world.events().is_empty());
    assert!(world.spawns().is_empty());
}

#[test]
fn a_door_of_an_older_protocol_is_replaced_on_the_same_port_once_it_has_authenticated() {
    for protocol in [None, Some(6), Some(8), Some(FRONT_DOOR_PROTOCOL - 1)] {
        let world = World::new((REPLACEMENT, PORT), true);
        world.ready(PORT, DOOR, protocol);
        let ensured = world.ensure().unwrap();
        assert_eq!(world.signals(), [format!("SIGTERM {DOOR}")], "{protocol:?}");
        assert_eq!(world.spawns(), [REPLACEMENT]);
        assert_eq!(world.probed.lock().unwrap()[0], PORT);
        assert_eq!(ensured.port, PORT);
        assert_eq!(world.token(LAUNCHER), Some(ensured.token));
    }
}

#[test]
fn a_door_of_a_newer_protocol_is_joined_so_an_older_launcher_never_downgrades_it() {
    let world = World::serving();
    world.ready(PORT, DOOR, Some(FRONT_DOOR_PROTOCOL + 1));
    world.ensure().unwrap();
    assert!(world.events().is_empty());
    assert!(world.spawns().is_empty());
}

#[test]
fn a_process_whose_listener_does_not_authenticate_is_never_signalled() {
    for protocol in [None, Some(FRONT_DOOR_PROTOCOL)] {
        for replace in [None, Some(RequestedReplacementReason::RestartCommand)] {
            let world = World::beside_a_stranger(protocol);
            let ensured = world.ensure_as(LAUNCHER, replace, world.ports()).unwrap();
            assert_eq!(ensured.port, REPLACEMENT_PORT);
            assert_eq!(world.token(LAUNCHER), Some(ensured.token));
            let strangers = format!(" {DOOR}");
            assert!(!world.signals().iter().any(|s| s.ends_with(&strangers)));
            let probed = world.probed.lock().unwrap().clone();
            assert!(probed.iter().filter(|port| **port == HOSTILE_PORT).count() > 1);
        }
    }
}

#[test]
fn a_started_door_whose_listener_does_not_authenticate_is_refused_with_nothing_registered() {
    let world = World::new((DOOR, HOSTILE_PORT), true);
    let refused = world.ensure().unwrap_err().0;
    for named in [
        format!("127.0.0.1:{HOSTILE_PORT}"),
        "self-signed certificate".to_owned(),
        world.paths.frontdoor_log_path.clone(),
    ] {
        assert!(refused.contains(&named), "{refused}");
    }
    assert_eq!(world.token(LAUNCHER), None);
}

#[test]
fn an_older_door_that_survives_being_killed_fails_the_launch() {
    let world = World::serving();
    world.ready(PORT, DOOR, None);
    *world.on_stop.lock().unwrap() = OnStop::Survives;
    let refused = world.ensure().unwrap_err().0;
    let expected = "asked to be replaced and did not exit";
    assert!(refused.contains(expected), "{refused}");
}

#[test]
fn a_door_that_misses_a_probe_or_two_is_kept() {
    let world = World::serving();
    world.missed_probes.store(2, Ordering::Relaxed);
    assert_eq!(world.ensure().unwrap().port, PORT);
    assert!(world.events().is_empty());
    assert!(world.spawns().is_empty());
}

#[test]
fn an_idle_door_that_stopped_answering_is_replaced_on_the_same_port() {
    let world = World::wedged();
    // Neither holds this door: one is served by another living door, the other has ended.
    world.alive.lock().unwrap().insert(OTHER_DOOR);
    world.register(OTHER_LAUNCHER, Some(OTHER_DOOR));
    world.register(DEAD, Some(DOOR));
    assert_eq!(world.ensure().unwrap().port, PORT);
    assert_eq!(
        world.events(),
        [
            replacement_line("probe-failed-idle", "SIGTERM", FRONT_DOOR_PROTOCOL, 0),
            format!("SIGTERM {DOOR}"),
        ]
    );
    assert_eq!(world.spawns(), [REPLACEMENT]);
}

#[test]
fn a_door_that_stopped_answering_is_left_alone_while_a_live_session_may_be_using_it() {
    // Served by this door, recorded without saying which, and served by a door that has gone, whose addresses this one took.
    for served_by in [Some(DOOR), None, Some(DEAD)] {
        let world = World::wedged();
        world.register(OTHER_LAUNCHER, served_by);
        let refused = world.ensure().unwrap_err().0;
        assert!(
            refused.contains("1 live session(s) are using it")
                && refused.contains("agent-shim frontdoor restart"),
            "{refused}"
        );
        assert!(world.events().is_empty());
        assert!(world.spawns().is_empty());
        assert_eq!(world.token(LAUNCHER), None);
    }
}

#[test]
fn a_busy_door_still_serves_the_launch_once_it_answers_within_the_wait() {
    let world = World::wedged();
    world.missed_probes.store(MISSED_PROBES, Ordering::Relaxed);
    world.register(OTHER_LAUNCHER, Some(DOOR));
    assert_eq!(world.ensure().unwrap().port, PORT);
    assert!(world.events().is_empty());
    assert!(world.spawns().is_empty());
}

// A launch planned inside the door that serves it.

#[test]
fn a_launch_planned_inside_the_door_takes_its_addresses_without_probing_or_waiting() {
    let world = World::wedged();
    let ensured = world.ensure_as(DOOR, None, world.ports()).unwrap();
    assert_eq!((ensured.port, ensured.connect_port), (PORT, CONNECT_PORT));
    assert!(world.probed.lock().unwrap().is_empty());
    assert!(world.events().is_empty());
    assert!(world.spawns().is_empty());
    assert_eq!(world.slept(), 0);
    assert_eq!(world.token(DOOR), Some(ensured.token));
}

#[test]
fn a_launcher_that_only_shares_the_doors_pid_is_held_to_the_probe() {
    let world = World::serving();
    world.missed_probes.store(NEVER, Ordering::Relaxed);
    let refused = world.ensure_as(DOOR, None, world.ports());
    refused.expect_err("the listener never answers");
    assert!(!world.probed.lock().unwrap().is_empty());
    assert_eq!(world.token(DOOR), None);
}

#[test]
fn a_restart_asked_for_inside_the_door_still_replaces_it() {
    let world = World::handover(OnHandover::HandsOver);
    let result = world.restart_as(DOOR, RequestedReplacementReason::RestartCommand);
    assert_eq!(result, restarted(SUCCESSOR));
    assert_eq!(world.signals(), [format!("SIGUSR2 {DOOR}")]);
}

// Starting and restarting by command.

#[test]
fn start_brings_a_door_up_once_and_leaves_no_session_of_its_own() {
    let world = World::new((DOOR, PORT), true);
    let start = || start_front_door(&world.paths, LAUNCHER, world.ports()).unwrap();
    assert_eq!(start(), StartFrontDoorResult::Started { pid: DOOR });
    assert_eq!(world.token(LAUNCHER), None);
    assert_eq!(start(), StartFrontDoorResult::AlreadyRunning { pid: DOOR });
    assert_eq!(world.spawns(), [DOOR]);
}

#[test]
fn restart_replaces_a_serving_door_and_starts_nothing_when_none_serves() {
    let world = World::serving();
    assert_eq!(world.restart(), restarted(REPLACEMENT));
    assert_eq!(
        world.events(),
        [
            replacement_line("restart-command", "SIGTERM", FRONT_DOOR_PROTOCOL, 0),
            format!("SIGTERM {DOOR}"),
        ]
    );
    assert_eq!(world.token(LAUNCHER), None);

    let idle = World::new((DOOR, PORT), true);
    assert_eq!(idle.restart(), RestartFrontDoorResult::NotRunning);
    assert!(idle.spawns().is_empty());
}

#[test]
fn restart_retires_a_door_that_stopped_answering_even_with_live_sessions() {
    let (term, kill) = (format!("SIGTERM {DOOR}"), format!("SIGKILL {DOOR}"));
    for (on_stop, signals) in [
        (OnStop::Exits, vec![term.clone()]),
        (OnStop::Ignores, vec![term, kill]),
    ] {
        let world = World::wedged();
        *world.on_stop.lock().unwrap() = on_stop;
        world.register(OTHER_LAUNCHER, Some(DOOR));
        assert_eq!(world.restart(), restarted(REPLACEMENT));
        assert_eq!(world.signals(), signals);
    }
}

// The cause of a door's exit, written to its own log before the signal.

#[test]
fn an_older_protocol_is_recorded_with_both_protocols_and_the_sessions_cut_off() {
    let world = World::serving();
    world.ready(PORT, DOOR, None);
    world.register(OTHER_LAUNCHER, Some(DOOR));
    world.ensure().unwrap();
    assert_eq!(
        world.events(),
        [
            replacement_line("protocol-older", "SIGTERM", 0, 1),
            format!("SIGTERM {DOOR}"),
        ]
    );
}

#[test]
fn killing_a_door_that_ignored_the_stop_is_recorded_as_its_own_line() {
    let world = World::serving();
    *world.on_stop.lock().unwrap() = OnStop::Ignores;
    assert_eq!(world.restart(), restarted(REPLACEMENT));
    assert_eq!(
        world.events(),
        [
            replacement_line("restart-command", "SIGTERM", FRONT_DOOR_PROTOCOL, 0),
            format!("SIGTERM {DOOR}"),
            replacement_line("restart-command", "SIGKILL", FRONT_DOOR_PROTOCOL, 0),
            format!("SIGKILL {DOOR}"),
        ]
    );
}

// Doors that drain, and doors that hand their listeners over.

#[test]
fn a_door_that_drains_is_replaced_once_it_releases_its_addresses_and_is_not_killed() {
    let world = World::serving();
    *world.on_stop.lock().unwrap() = OnStop::Drains;
    assert_eq!(world.restart(), restarted(REPLACEMENT));
    assert_eq!(world.signals(), [format!("SIGTERM {DOOR}")]);
    assert!(world.alive.lock().unwrap().contains(&DOOR));
}

#[test]
fn a_door_that_hands_over_is_asked_not_stopped_and_its_own_successor_is_joined() {
    use RequestedReplacementReason::{RestartCommand, UpdateRestart};
    for (reason, named) in [
        (RestartCommand, "restart-command"),
        (UpdateRestart, "update-restart"),
    ] {
        let world = World::handover(OnHandover::HandsOver);
        assert_eq!(world.restart_as(LAUNCHER, reason), restarted(SUCCESSOR));
        assert_eq!(
            world.events(),
            [
                replacement_line(named, "SIGUSR2", FRONT_DOOR_PROTOCOL, 0),
                format!("SIGUSR2 {DOOR}"),
            ]
        );
        assert!(world.spawns().is_empty());
        assert_eq!(world.token(LAUNCHER), None);
    }
}

#[test]
fn a_door_whose_handover_fails_and_drains_is_followed_by_an_ordinary_start() {
    let world = World::handover(OnHandover::Fails);
    assert_eq!(world.restart(), restarted(REPLACEMENT));
    assert_eq!(world.spawns(), [REPLACEMENT]);
    assert_eq!(world.signals(), [format!("SIGUSR2 {DOOR}")]);
}

#[test]
fn a_door_that_never_acts_on_the_request_is_stopped_after_its_handover_budget() {
    let world = World::handover(OnHandover::Ignores);
    assert_eq!(world.restart(), restarted(REPLACEMENT));
    assert_eq!(
        world.signals(),
        [format!("SIGUSR2 {DOOR}"), format!("SIGTERM {DOOR}")]
    );
    assert!(world.clock.load(Ordering::Relaxed) >= FRONTDOOR_START_TIMEOUT_MS);
}

#[test]
fn a_door_that_would_not_understand_the_request_is_stopped_the_ordinary_way() {
    let stopped = [format!("SIGTERM {DOOR}")];

    let older = World::handover(OnHandover::HandsOver);
    older.ready(PORT, DOOR, Some(FRONT_DOOR_HANDOVER_PROTOCOL - 1));
    older.restart();
    assert_eq!(older.signals(), stopped);

    let unconfirmed = World::handover(OnHandover::HandsOver);
    unconfirmed.own.lock().unwrap().clear();
    unconfirmed.restart();
    assert_eq!(unconfirmed.signals(), stopped);

    let undeliverable = World::handover(OnHandover::HandsOver);
    let ports = EnsureFrontDoorPorts {
        request_handover: None,
        ..undeliverable.ports()
    };
    let reason = RequestedReplacementReason::RestartCommand;
    restart_front_door(&undeliverable.paths, LAUNCHER, reason, ports).unwrap();
    assert_eq!(undeliverable.signals(), stopped);

    let found_older = World::handover(OnHandover::HandsOver);
    found_older.ready(PORT, DOOR, Some(FRONT_DOOR_PROTOCOL - 1));
    found_older.ensure().unwrap();
    assert_eq!(found_older.signals(), stopped);
}
