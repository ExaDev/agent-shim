//! The life of one front door generation, from claiming its files to leaving them, over real files with listeners, a clock and a process table of the test's own.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::handover::{HandoverListenerName, HandoverOutcome, Predecessor};
use agent_shim_door::listeners::FrontDoorListenerHandle;
use agent_shim_door::registry::LiveSessionRegistry;
use agent_shim_door::state::{
    DoorFs, FRONT_DOOR_PROTOCOL, FileFingerprint, FrontDoorSession, FrontDoorSessionSummary,
    FrontDoorState, RealDoorFs, read_front_door_state, write_front_door_session,
    write_front_door_state,
};
use agent_shim_door::supervisor::{
    DoorHealthSink, FRONTDOOR_SUPERVISOR_STILL_RUNNING, FrontDoorSupervisorPorts, HandoverHooks,
    OwnExecutableStat, RespawnChain, RunFrontDoorSupervisorOptions, StartListenerFn,
    await_pid_exit, run_front_door_supervisor,
};
use agent_shim_door::watchdog::{DoorWatchdog, WatchdogConfig};
use agent_shim_net::http_client::ListenSource;
use tokio::sync::watch;

const OWN: u32 = 500;
const OWNER: u32 = 600;
const LAUNCH: u32 = 701;
const LATER: u32 = 702;
const GENERATION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const OTHER_GENERATION: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const PORTS: [u16; 3] = [18001, 18002, 18003];
const IDLE_MINUTES: u64 = 10;
const MINUTE_MS: u64 = 60_000;

type Done = Pin<Box<dyn Future<Output = ()> + Send>>;
type Step = Box<dyn FnOnce(&World) + Send>;

/// Real files of which writes to names with one ending fail, as on a full disk.
struct Files(&'static str);

impl DoorFs for Files {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        RealDoorFs.read_file_utf8(path)
    }
    fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
        if !self.0.is_empty() && path.ends_with(self.0) {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        RealDoorFs.write_file_private(path, content)
    }
    fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
        RealDoorFs.write_file_exclusive(path, content)
    }
    fn mkdirp(&self, dir: &Path) -> io::Result<()> {
        RealDoorFs.mkdirp(dir)
    }
    fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
        RealDoorFs.mkdir_private(dir)
    }
    fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
        RealDoorFs.readdir(dir)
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

struct World {
    root: PathBuf,
    paths: LayoutPaths,
    clock: AtomicU64,
    ticks: AtomicU64,
    /// What happens while the door waits after each tick, by the tick's number.
    after: Mutex<BTreeMap<u64, Step>>,
    alive: Mutex<HashSet<u32>>,
    binary: Mutex<Option<u64>>,
    /// What each listener answers in place of its usual port.
    listeners: Mutex<BTreeMap<&'static str, Result<u16, String>>>,
    asked_ports: Mutex<Vec<Option<u16>>>,
    events: Mutex<Vec<String>>,
    logs: Mutex<Vec<String>>,
    /// Lets each draining listener finish.
    drained: watch::Sender<bool>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Listener {
    name: &'static str,
    port: u16,
    world: Arc<World>,
}

impl FrontDoorListenerHandle for Listener {
    fn port(&self) -> u16 {
        self.port
    }
    #[cfg(unix)]
    fn clone_listening_fd(
        &self,
    ) -> Pin<Box<dyn Future<Output = io::Result<std::os::fd::OwnedFd>> + Send + '_>> {
        Box::pin(async { Err(io::Error::from(io::ErrorKind::Unsupported)) })
    }
    fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            self.world.event(format!("{} released", self.name));
            let mut drained = self.world.drained.subscribe();
            let _ = drained.wait_for(|done| *done).await;
        })
    }
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.world.event(format!("{} closed", self.name));
        Box::pin(async {})
    }
}

impl DoorHealthSink for World {
    fn generation(&self, provider: u16, connect: u16, direct: u16) {
        self.event(format!("generation {provider} {connect} {direct}"));
    }
    fn listener_failed(&self, listener: &str, message: &str) {
        self.event(format!("{listener} failed: {message}"));
    }
    fn binary_turnover(&self) {
        self.event("binary turnover");
    }
    fn idle_shutdown(&self) {
        self.event("idle shutdown");
    }
    fn superseded(&self, owner: u32) {
        self.event(format!("superseded by {owner}"));
    }
    fn drained(&self) {
        self.event("drained");
    }
}

impl World {
    fn new() -> Arc<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-supervisor-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Arc::new(Self {
            paths: LayoutPaths::build(&root.to_string_lossy()),
            root,
            clock: AtomicU64::new(1_000),
            ticks: AtomicU64::new(0),
            after: Mutex::default(),
            alive: Mutex::new(HashSet::from([OWN, OWNER, LAUNCH, LATER])),
            binary: Mutex::new(Some(1)),
            listeners: Mutex::default(),
            asked_ports: Mutex::default(),
            events: Mutex::default(),
            logs: Mutex::default(),
            drained: watch::Sender::new(true),
        })
    }

    fn event(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn happened(&self, event: &str) -> bool {
        self.events().iter().any(|seen| seen == event)
    }

    fn logged(&self, text: &str) -> bool {
        self.logs.lock().unwrap().iter().any(|l| l.contains(text))
    }

    /// Runs `step` while the door waits after its `tick`th tick.
    fn after_tick(&self, tick: u64, step: impl FnOnce(&Self) + Send + 'static) {
        self.after.lock().unwrap().insert(tick, Box::new(step));
    }

    fn state_file(&self) -> &Path {
        Path::new(&self.paths.frontdoor_state_file)
    }

    fn state(&self) -> FrontDoorState {
        read_front_door_state(&RealDoorFs, self.state_file(), false)
            .unwrap()
            .unwrap_or_default()
    }

    fn write_state(&self, state: &FrontDoorState) {
        write_front_door_state(&RealDoorFs, self.state_file(), state).unwrap();
    }

    fn owned_by(&self, pid: u32) {
        self.write_state(&FrontDoorState {
            supervisor_pid: Some(pid),
            ..FrontDoorState::default()
        });
    }

    fn register(&self, pid: u32, supervisor_pid: Option<u32>) {
        let session = FrontDoorSession {
            pid,
            started_at: 1,
            token: format!("token-{pid}"),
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

    fn ends(&self, pid: u32) {
        self.alive.lock().unwrap().remove(&pid);
    }

    fn take_lock(&self) {
        std::fs::create_dir_all(&self.paths.frontdoor_dir).unwrap();
        std::fs::write(&self.paths.frontdoor_lock_file, "{\"pid\":42,\"at\":0}\n").unwrap();
    }

    fn is_locked(&self) -> bool {
        Path::new(&self.paths.frontdoor_lock_file).exists()
    }

    fn direct_record(&self) -> PathBuf {
        Path::new(&self.paths.frontdoor_direct_records_dir).join("500.json")
    }

    fn codex_record(&self) -> PathBuf {
        Path::new(&self.paths.frontdoor_dir).join("codex-homes/500.json")
    }

    fn draining_mark(&self) -> PathBuf {
        Path::new(&self.paths.frontdoor_draining_dir).join("500")
    }

    fn generation_dir(&self, generation: &str) -> PathBuf {
        let supervisors = Path::new(&self.paths.catalogue_dir).join("supervisors/500");
        supervisors.join(generation)
    }

    fn listener(self: &Arc<Self>, name: &'static str, usual: u16) -> StartListenerFn {
        let world = Arc::clone(self);
        Arc::new(move |source| {
            world.asked_ports.lock().unwrap().push(match source {
                ListenSource::PreferredPort(port) => port,
                ListenSource::Inherit(_) => Some(0),
            });
            let answer = world.listeners.lock().unwrap().get(name).cloned();
            let world = Arc::clone(&world);
            Box::pin(async move {
                let port = answer.unwrap_or(Ok(usual))?;
                let listener: Arc<dyn FrontDoorListenerHandle> =
                    Arc::new(Listener { name, port, world });
                Ok(listener)
            })
        })
    }

    fn ports(self: &Arc<Self>) -> FrontDoorSupervisorPorts {
        let w = || Arc::clone(self);
        let (serving, now, sleep, running, among) = (w(), w(), w(), w(), w());
        let (hub, seen, binary, quota, log) = (w(), w(), w(), w(), w());
        let fs: Arc<dyn DoorFs> = Arc::new(Files(""));
        FrontDoorSupervisorPorts {
            registry: Arc::new(LiveSessionRegistry::new(
                Arc::clone(&fs),
                PathBuf::from(&self.paths.frontdoor_sessions_dir),
            )),
            fs,
            paths: self.paths.clone(),
            own_pid: OWN,
            codex_home: "/accounts/first".to_owned(),
            catalogue_generation: GENERATION.to_owned(),
            on_serving: Arc::new(move || {
                let port = serving.state().port;
                serving.event(format!("serving, recorded on {port:?}"));
            }),
            now: Arc::new(move || now.clock.load(Ordering::SeqCst)),
            sleep: Arc::new(move |waited| {
                let waited = u64::try_from(waited.as_millis()).unwrap();
                sleep.clock.fetch_add(waited, Ordering::SeqCst);
                let tick = sleep.ticks.fetch_add(1, Ordering::SeqCst) + 1;
                let step = sleep.after.lock().unwrap().remove(&tick);
                if let Some(step) = step {
                    step(&sleep);
                }
                Box::pin(tokio::task::yield_now())
            }),
            is_running: Arc::new(move |pid| {
                running.event(format!("asked at once about {pid}"));
                running.alive.lock().unwrap().contains(&pid)
            }),
            running_among: Arc::new(move |pids| {
                let alive = among.alive.lock().unwrap();
                let running = pids.into_iter().filter(|pid| alive.contains(pid)).collect();
                Box::pin(async move { running })
            }),
            start_provider_listener: self.listener("provider", PORTS[0]),
            start_connect_listener: self.listener("connect", PORTS[1]),
            start_direct_listener: self.listener("direct", PORTS[2]),
            close_rc_stream_hub: Arc::new(move || {
                hub.event("streams closed");
                Box::pin(async {})
            }),
            start_watchdog: None,
            retire: None,
            handover: None,
            predecessor: None,
            respawn_chain: None,
            stop_background_work: None,
            observe_launch_registry: Arc::new(move |listed, pruned| {
                let pids = |sessions: &[FrontDoorSessionSummary]| -> Vec<u32> {
                    sessions.iter().map(|session| session.pid).collect()
                };
                seen.event(format!("launches {:?} ended {pruned:?}", pids(listed)));
            }),
            door_health: w(),
            stat_own_executable: Arc::new(move || {
                let ino = (*binary.binary.lock().unwrap())?;
                Some(OwnExecutableStat {
                    dev: 1,
                    ino,
                    size: 1,
                    mtime_ms: 1,
                })
            }),
            check_quota_expiry: Arc::new(move || quota.event("quota checked")),
            log: Arc::new(move |line| log.logs.lock().unwrap().push(line.to_owned())),
        }
    }

    async fn run(self: &Arc<Self>) -> i32 {
        self.run_with(self.ports()).await
    }

    async fn run_with(&self, ports: FrontDoorSupervisorPorts) -> i32 {
        let run = run_front_door_supervisor(
            IDLE_MINUTES,
            ports,
            RunFrontDoorSupervisorOptions::default(),
        );
        tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("the door exits")
    }

    /// Runs a door that is expected still to serve after `ticks` ticks.
    async fn serves_for(self: &Arc<Self>, ticks: u64, ports: FrontDoorSupervisorPorts) {
        let options = RunFrontDoorSupervisorOptions {
            tick_limit: Some(ticks),
        };
        let code = run_front_door_supervisor(IDLE_MINUTES, ports, options).await;
        assert_eq!(code, FRONTDOOR_SUPERVISOR_STILL_RUNNING);
    }
}

const CLOSED: [&str; 4] = [
    "direct closed",
    "connect closed",
    "provider closed",
    "streams closed",
];

// Starting.

#[tokio::test]
async fn a_door_records_what_it_serves_on_before_anything_reads_it() {
    let world = World::new();
    world.take_lock();
    world.register(LAUNCH, Some(OWN));
    world.serves_for(1, world.ports()).await;
    let state = world.state();
    assert_eq!(state.protocol, Some(FRONT_DOOR_PROTOCOL));
    assert_eq!(state.supervisor_pid, Some(OWN));
    assert_eq!(
        [state.port, state.connect_port, state.direct_port],
        PORTS.map(Some)
    );
    assert_eq!(
        [
            state.last_port,
            state.last_connect_port,
            state.last_direct_port
        ],
        PORTS.map(Some)
    );
    assert!(!world.is_locked());
    assert!(world.direct_record().exists());
    let codex = std::fs::read_to_string(world.codex_record()).unwrap();
    assert!(codex.contains("/accounts/first") && codex.contains(GENERATION));
    assert_eq!(
        world.events()[..2],
        [
            "serving, recorded on Some(18001)".to_owned(),
            "generation 18001 18002 18003".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_door_asks_for_the_ports_the_last_one_served_on_and_keeps_the_ones_it_gets() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    world.write_state(&FrontDoorState {
        supervisor_pid: Some(DEAD),
        last_port: Some(17001),
        last_connect_port: Some(18002),
        last_direct_port: Some(17003),
        ..FrontDoorState::default()
    });
    world.serves_for(1, world.ports()).await;
    assert_eq!(
        *world.asked_ports.lock().unwrap(),
        [Some(17001), Some(18002), Some(17003)]
    );
    assert!(world.logged("sticky port 17001 was occupied; moving to 18001"));
    assert!(!world.logged("sticky CONNECT port"));
    assert!(world.logged("sticky direct port 17003 was occupied; moving to 18003"));
    assert_eq!(world.state().last_port, Some(18001));
}

const DEAD: u32 = 999;

#[tokio::test]
async fn a_listener_that_cannot_start_is_recorded_and_closes_what_had_started() {
    for (name, what, closed) in [
        ("provider", "the provider listener", vec![]),
        ("connect", "the CONNECT surface", vec!["provider closed"]),
        (
            "direct",
            "the direct listener",
            vec!["connect closed", "provider closed"],
        ),
    ] {
        let world = World::new();
        world.take_lock();
        let refused = Err("no ports left".to_owned());
        world.listeners.lock().unwrap().insert(name, refused);
        let mut ports = world.ports();
        ports.start_watchdog = Some(Arc::new(|| panic!("the door never served")));
        assert_eq!(world.run_with(ports).await, 1);
        let message = format!("could not start {what}: no ports left");
        let state = world.state();
        assert_eq!(state.last_error.as_deref(), Some(message.as_str()));
        assert_eq!(state.supervisor_pid, None);
        assert!(!world.is_locked());
        assert!(world.logged(&message));
        let mut expected: Vec<String> = closed.into_iter().map(str::to_owned).collect();
        expected.push(format!("{name} failed: no ports left"));
        expected.push("streams closed".to_owned());
        assert_eq!(world.events(), expected);
    }
}

#[tokio::test]
async fn a_door_that_cannot_record_what_it_serves_on_says_so_and_does_not_serve() {
    for file in ["frontdoor/state.json", "500.json"] {
        let world = World::new();
        world.take_lock();
        let mut ports = world.ports();
        ports.fs = Arc::new(Files(file));
        assert_eq!(world.run_with(ports).await, 1, "{file}");
        assert!(world.logged("could not record"), "{file}");
        assert!(!world.events().iter().any(|e| e.starts_with("generation")));
        assert!(!world.is_locked());
    }
}

/// Runs a door whose provider listener fails, in place `generation` of a respawn chain.
async fn failed_start(generation: u32, predecessor: bool) -> Arc<World> {
    let world = World::new();
    let refused = Err("no ports left".to_owned());
    world.listeners.lock().unwrap().insert("provider", refused);
    let next = Arc::clone(&world);
    let mut ports = world.ports();
    ports.respawn_chain = Some(RespawnChain {
        generation,
        start_next: Arc::new(move || -> Done {
            next.event(format!("next started, locked {}", next.is_locked()));
            Box::pin(async {})
        }),
    });
    if predecessor {
        ports.predecessor = Some(Arc::new(Old(Arc::clone(&world))));
    }
    assert_eq!(world.run_with(ports).await, 1);
    world
}

#[tokio::test]
async fn only_a_door_of_the_watchdogs_chain_that_nobody_waits_on_starts_the_next() {
    let chained = failed_start(2, false).await;
    assert_eq!(
        chained.events()[1..],
        [
            "streams closed".to_owned(),
            "next started, locked false".to_owned()
        ]
    );
    assert!(chained.logged("it starts generation 3"));
    for world in [failed_start(0, false).await, failed_start(2, true).await] {
        assert!(!world.events().iter().any(|e| e.starts_with("next")));
    }
}

#[tokio::test]
async fn a_door_clears_its_own_earlier_catalogues_when_it_serves_and_its_own_when_it_goes() {
    let world = World::new();
    for generation in [GENERATION, OTHER_GENERATION] {
        std::fs::create_dir_all(world.generation_dir(generation)).unwrap();
    }
    world.register(LAUNCH, Some(OWN));
    world.after_tick(1, |world| {
        assert!(world.generation_dir(GENERATION).exists());
        assert!(!world.generation_dir(OTHER_GENERATION).exists());
        world.ends(LAUNCH);
    });
    assert_eq!(world.run().await, 0);
    assert!(!world.generation_dir(GENERATION).exists());
}

// Serving.

#[tokio::test]
async fn a_launch_is_admitted_from_its_first_request_until_the_tick_that_finds_it_ended() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    let ports = world.ports();
    let registry = Arc::clone(&ports.registry);
    let admits = move |pid: u32| registry.admits(&format!("token-{pid}")).unwrap();
    let (early, late) = (admits.clone(), admits);
    world.after_tick(1, move |world| {
        world.register(LATER, Some(OWN));
        assert!(early(LATER) && early(LAUNCH));
        world.ends(LATER);
    });
    world.after_tick(2, move |_| assert!(!late(LATER) && late(LAUNCH)));
    world.serves_for(3, ports).await;
    let launches: Vec<String> = world
        .events()
        .into_iter()
        .filter(|event| event.starts_with("launches"))
        .collect();
    assert_eq!(
        launches,
        [
            "launches [701] ended []",
            "launches [701, 702] ended [702]",
            "launches [701] ended []",
        ]
    );
    let checks = world
        .events()
        .iter()
        .filter(|e| *e == "quota checked")
        .count();
    assert_eq!(checks, 3);
    assert!(
        !world
            .events()
            .iter()
            .any(|e| e.starts_with("asked at once"))
    );
}

#[tokio::test]
async fn the_idle_window_starts_again_when_a_launch_arrives_within_it() {
    let world = World::new();
    world.after_tick(1, |world| {
        world.clock.fetch_add(9 * MINUTE_MS, Ordering::SeqCst);
        world.register(LAUNCH, Some(OWN));
    });
    world.after_tick(2, |world| world.ends(LAUNCH));
    // Past the first window, not past the one that started when the launch ended.
    world.after_tick(3, |world| {
        world.clock.fetch_add(5 * MINUTE_MS, Ordering::SeqCst);
    });
    world.after_tick(4, |world| {
        world.event("still serving");
        world.clock.fetch_add(5 * MINUTE_MS, Ordering::SeqCst);
    });
    assert_eq!(world.run().await, 0);
    let events = world.events();
    let at = |event: &str| events.iter().position(|seen| seen == event);
    assert!(at("still serving").unwrap() < at("idle shutdown").unwrap());
}

#[tokio::test]
async fn an_idle_door_closes_its_listeners_then_its_streams_and_keeps_only_its_addresses() {
    let world = World::new();
    world.after_tick(1, |world| {
        world
            .clock
            .fetch_add(IDLE_MINUTES * MINUTE_MS, Ordering::SeqCst);
    });
    assert_eq!(world.run().await, 0);
    let events = world.events();
    let end = events.iter().position(|e| e == "idle shutdown").unwrap();
    assert_eq!(events[end + 1..], CLOSED);
    let state = world.state();
    assert_eq!((state.supervisor_pid, state.port), (None, None));
    assert_eq!(state.last_port, Some(PORTS[0]));
    assert!(!world.direct_record().exists());
    assert!(!world.codex_record().exists());
}

#[tokio::test]
async fn a_replaced_binary_turns_the_door_over_once_no_launch_is_live() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    world.after_tick(1, |world| *world.binary.lock().unwrap() = Some(2));
    world.after_tick(3, |world| {
        world.event("the launch ends");
        world.ends(LAUNCH);
    });
    assert_eq!(world.run().await, 0);
    let events = world.events();
    let end = events.iter().position(|e| e == "the launch ends").unwrap();
    assert_eq!(
        events[end + 1..],
        [
            "launches [701] ended [701]",
            "quota checked",
            "binary turnover",
            CLOSED[0],
            CLOSED[1],
            CLOSED[2],
            CLOSED[3],
        ]
    );
}

#[tokio::test]
async fn a_binary_replaced_while_the_door_starts_is_left_for_the_second_tick() {
    let world = World::new();
    let mut ports = world.ports();
    let replaced = Arc::clone(&world);
    ports.on_serving = Arc::new(move || *replaced.binary.lock().unwrap() = Some(2));
    assert_eq!(world.run_with(ports).await, 0);
    assert!(world.happened("binary turnover"));
    assert_eq!(world.ticks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_binary_that_cannot_be_read_or_reads_the_same_again_is_not_a_replaced_one() {
    let unknown = World::new();
    *unknown.binary.lock().unwrap() = None;
    unknown.after_tick(1, |world| *world.binary.lock().unwrap() = Some(2));
    unknown.serves_for(4, unknown.ports()).await;

    let absent = World::new();
    absent.after_tick(1, |world| *world.binary.lock().unwrap() = None);
    absent.after_tick(3, |world| *world.binary.lock().unwrap() = Some(1));
    absent.serves_for(5, absent.ports()).await;
}

#[tokio::test]
async fn the_watchdog_starts_only_once_the_listeners_are_up() {
    let world = World::new();
    let watched = Arc::clone(&world);
    let mut ports = world.ports();
    ports.start_watchdog = Some(Arc::new(move || {
        watched.event("watchdog started");
        DoorWatchdog::start(WatchdogConfig::default())
    }));
    world.serves_for(1, ports).await;
    assert_eq!(world.events()[1], "generation 18001 18002 18003");
    assert_eq!(world.events()[2], "watchdog started");
}

// Another door takes over.

#[tokio::test]
async fn a_superseded_door_serves_its_own_launches_to_their_end_and_no_others() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    // Sent to the owner before it had taken over.
    world.register(703, Some(OWNER));
    world.alive.lock().unwrap().insert(703);
    world.after_tick(1, |world| world.owned_by(OWNER));
    // In the tick after the takeover: it may have read the state before the owner replaced it.
    world.after_tick(2, |world| world.register(LATER, Some(OWN)));
    world.after_tick(4, |world| world.ends(LAUNCH));
    world.after_tick(6, |world| {
        assert!(!world.happened("drained"));
        world.ends(LATER);
    });
    assert_eq!(world.run().await, 0);
    assert_eq!(world.ticks.load(Ordering::SeqCst), 6);
    let events = world.events();
    let noticed = events.iter().position(|e| e == "superseded by 600");
    let done = events.iter().position(|e| e == "drained").unwrap();
    assert!(noticed.unwrap() < done);
    assert_eq!(events[done + 1..], CLOSED);
    assert_eq!(world.state().supervisor_pid, Some(OWNER));
}

#[tokio::test]
async fn a_superseded_door_does_not_wait_for_sessions_doors_hold_for_themselves() {
    let world = World::new();
    world.register(OWN, None);
    world.register(OWNER, None);
    world.after_tick(1, |world| world.owned_by(OWNER));
    assert_eq!(world.run().await, 0);
    assert_eq!(world.ticks.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_state_file_naming_a_door_that_has_gone_supersedes_nobody() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    world.after_tick(1, |world| world.owned_by(DEAD));
    world.serves_for(4, world.ports()).await;
    assert!(!world.events().iter().any(|e| e.starts_with("superseded")));
}

// Retiring by draining.

/// Ports whose door is asked to retire by the returned sender.
fn retirable(world: &Arc<World>) -> (FrontDoorSupervisorPorts, watch::Sender<bool>) {
    let (retire, asked) = watch::channel(false);
    let stopped = Arc::clone(world);
    let mut ports = world.ports();
    ports.retire = Some(asked);
    ports.stop_background_work = Some(Arc::new(move || stopped.event("background work stopped")));
    (ports, retire)
}

#[tokio::test]
async fn a_retiring_door_gives_up_its_addresses_and_stays_until_its_connections_end() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    world.drained.send_replace(false);
    let (ports, retire) = retirable(&world);
    world.after_tick(1, move |_| {
        retire.send_replace(true);
    });
    let running = Arc::clone(&world);
    let door = tokio::spawn(async move { running.run_with(ports).await });
    while !world.happened("streams closed") {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!door.is_finished());
    assert!(world.draining_mark().exists());
    assert!(world.direct_record().exists());
    let state = world.state();
    assert_eq!(
        (state.supervisor_pid, state.last_port),
        (None, Some(PORTS[0]))
    );
    let events = world.events();
    let begun = events.iter().position(|e| e == "background work stopped");
    assert_eq!(
        events[begun.unwrap() + 1..],
        [
            "direct released",
            "connect released",
            "provider released",
            "streams closed"
        ]
    );

    world.drained.send_replace(true);
    assert_eq!(door.await.unwrap(), 0);
    assert!(!world.draining_mark().exists());
    assert!(!world.direct_record().exists());
    assert!(!world.codex_record().exists());
}

#[tokio::test]
async fn a_door_asked_to_exit_before_its_first_tick_or_during_a_wait_does_not_tick_again() {
    let before = World::new();
    let (ports, retire) = retirable(&before);
    retire.send_replace(true);
    assert_eq!(before.run_with(ports).await, 0);
    assert!(!before.events().iter().any(|e| e.starts_with("launches")));

    let during = World::new();
    let (mut ports, retire) = retirable(&during);
    let retire = Arc::new(retire);
    ports.sleep = Arc::new(move |_| {
        retire.send_replace(true);
        Box::pin(std::future::pending())
    });
    assert_eq!(during.run_with(ports).await, 0);
    let ticks = during
        .events()
        .iter()
        .filter(|e| *e == "quota checked")
        .count();
    assert_eq!(ticks, 1);
}

#[tokio::test]
async fn a_retiring_door_leaves_the_state_of_the_one_that_took_over() {
    let world = World::new();
    let (ports, retire) = retirable(&world);
    world.after_tick(1, move |world| {
        world.owned_by(OWNER);
        retire.send_replace(true);
    });
    assert_eq!(world.run_with(ports).await, 0);
    assert_eq!(world.state().supervisor_pid, Some(OWNER));
}

// Handing the listeners over.

/// Ports whose door is asked to hand over by the returned sender, and whose handover ends in `outcome`.
fn handing_over(
    world: &Arc<World>,
    outcome: &HandoverOutcome,
) -> (FrontDoorSupervisorPorts, watch::Sender<bool>) {
    let (request, requested) = watch::channel(false);
    let (ran, outcome) = (Arc::clone(world), outcome.clone());
    let mut ports = world.ports();
    ports.handover = Some(HandoverHooks {
        requested,
        run: Arc::new(move |sockets| {
            let handed = [&sockets.provider, &sockets.connect, &sockets.direct];
            assert_eq!(handed.map(|listener| listener.port()), PORTS);
            assert!(!ran.happened("provider released"));
            ran.event("handed over");
            if let HandoverOutcome::Ok { successor_pid } = outcome {
                ran.owned_by(successor_pid);
            }
            let outcome = outcome.clone();
            Box::pin(async move { outcome })
        }),
    });
    (ports, request)
}

#[tokio::test]
async fn a_door_drains_only_once_its_successor_serves_and_names_it() {
    let world = World::new();
    let successor_pid = OWNER;
    let (ports, request) = handing_over(&world, &HandoverOutcome::Ok { successor_pid });
    world.after_tick(1, move |_| {
        request.send_replace(true);
    });
    assert_eq!(world.run_with(ports).await, 0);
    let events = world.events();
    let handed = events.iter().position(|e| e == "handed over").unwrap();
    assert_eq!(
        events[handed + 1..],
        [
            "superseded by 600",
            "direct released",
            "connect released",
            "provider released",
            "streams closed"
        ]
    );
    assert_eq!(world.state().supervisor_pid, Some(OWNER));
}

#[tokio::test]
async fn a_failed_handover_drains_the_ordinary_way_and_leaves_no_owner() {
    let world = World::new();
    let reason = "the successor exited".to_owned();
    let (ports, request) = handing_over(&world, &HandoverOutcome::Failed { reason });
    request.send_replace(true);
    assert_eq!(world.run_with(ports).await, 0);
    assert!(world.logged("the handover failed (the successor exited)"));
    assert!(world.happened("provider released"));
    assert_eq!(world.state().supervisor_pid, None);
}

#[tokio::test]
async fn a_superseded_door_ignores_a_request_to_hand_over() {
    let world = World::new();
    world.register(LAUNCH, Some(OWN));
    let successor_pid = OWNER;
    let (ports, request) = handing_over(&world, &HandoverOutcome::Ok { successor_pid });
    world.after_tick(1, |world| world.owned_by(OWNER));
    world.after_tick(2, move |_| {
        request.send_replace(true);
    });
    world.after_tick(4, |world| world.ends(LAUNCH));
    assert_eq!(world.run_with(ports).await, 0);
    assert!(!world.happened("handed over"));
    assert_eq!(world.ticks.load(Ordering::SeqCst), 4);
}

/// The door a successor takes its listeners from.
struct Old(Arc<World>);

impl Predecessor for Old {
    fn take(
        &self,
        listener: HandoverListenerName,
    ) -> Pin<Box<dyn Future<Output = Result<ListenSource, String>> + Send + '_>> {
        self.0.event(format!(
            "took {listener:?} from {:?}",
            self.0.state().supervisor_pid
        ));
        Box::pin(async {
            let socket = std::net::TcpListener::bind("127.0.0.1:0");
            Ok(ListenSource::Inherit(
                socket.map_err(|err| err.to_string())?,
            ))
        })
    }
    fn serving(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let owner = self.0.state().supervisor_pid;
        self.0.event(format!("told the old door, owner {owner:?}"));
        Box::pin(async {})
    }
}

#[tokio::test]
async fn a_successor_adopts_every_listener_and_is_the_owner_only_when_it_serves_them() {
    let world = World::new();
    world.owned_by(OWNER);
    world.take_lock();
    world.register(LAUNCH, Some(OWN));
    let mut ports = world.ports();
    ports.predecessor = Some(Arc::new(Old(Arc::clone(&world))));
    world.serves_for(1, ports).await;
    assert_eq!(
        world.events()[..6],
        [
            "took Provider from Some(600)",
            "took Connect from Some(600)",
            "took Direct from Some(600)",
            "serving, recorded on Some(18001)",
            "generation 18001 18002 18003",
            "told the old door, owner Some(500)",
        ]
    );
    // Adopted, never asked for by number.
    assert_eq!(*world.asked_ports.lock().unwrap(), [Some(0); 3]);
    // Another launcher's lock, since a successor is not started under one.
    assert!(world.is_locked());
}

#[tokio::test]
async fn a_successor_that_fails_leaves_the_old_door_the_owner_and_never_says_it_serves() {
    let world = World::new();
    world.owned_by(OWNER);
    world.take_lock();
    let refused = Err("adoption refused".to_owned());
    world.listeners.lock().unwrap().insert("direct", refused);
    let mut ports = world.ports();
    ports.predecessor = Some(Arc::new(Old(Arc::clone(&world))));
    assert_eq!(world.run_with(ports).await, 1);
    let state = world.state();
    assert_eq!(
        (state.supervisor_pid, state.last_error),
        (Some(OWNER), None)
    );
    assert!(world.is_locked());
    assert!(world.happened("connect closed") && world.happened("provider closed"));
    assert!(!world.events().iter().any(|e| e.starts_with("told")));
}

// Waiting for a predecessor to go.

#[tokio::test]
async fn a_door_started_for_another_waits_until_that_one_has_gone() {
    for gone_after in [0, 3] {
        let asked = AtomicU64::new(0);
        let clock = Arc::new(AtomicU64::new(0));
        let waits = Arc::clone(&clock);
        let waited = await_pid_exit(
            OWNER,
            |pid| {
                assert_eq!(pid, OWNER);
                asked.fetch_add(1, Ordering::SeqCst) < gone_after
            },
            || clock.load(Ordering::SeqCst),
            move |time| -> Done {
                let time = u64::try_from(time.as_millis()).unwrap();
                waits.fetch_add(time, Ordering::SeqCst);
                Box::pin(async {})
            },
        )
        .await;
        assert_eq!(asked.load(Ordering::SeqCst), gone_after + 1);
        assert_eq!(waited, clock.load(Ordering::SeqCst));
        assert_eq!(waited > 0, gone_after > 0);
    }
}
