//! What the door does for launches whose headroom supervisor has gone, over real files and a process table of the test's own.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::keepers::{
    HEADROOM_START_TIMEOUT_MS, HeadroomKeeper, HeadroomKeeperOutcome, HeadroomKeeperPorts,
    HeadroomSessionRecord, HeadroomStateRecord, SupervisorStart, list_headroom_sessions,
    write_headroom_session, write_headroom_state,
};
use agent_shim_door::state::RealDoorFs;

const DOOR: u32 = 500;
const LAUNCH: u32 = 701;
const OTHER_LAUNCH: u32 = 702;
const SUPERVISOR: u32 = 900;
const GONE: u32 = 901;
const ELSEWHERE: u32 = 902;

type Step = Box<dyn FnOnce(&World) + Send>;

struct World {
    root: PathBuf,
    paths: LayoutPaths,
    clock: AtomicU64,
    alive: Mutex<HashSet<u32>>,
    reads: Mutex<Vec<Vec<u32>>>,
    /// What happens between a liveness read being asked for and answered.
    during_read: Mutex<Option<Step>>,
    spawns: AtomicU64,
    spawn_fails: bool,
    logs: Mutex<Vec<String>>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn world(spawn_fails: bool) -> (Arc<World>, HeadroomKeeper) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "agent-shim-keeper-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let paths = LayoutPaths::build(&root.to_string_lossy());
    std::fs::create_dir_all(&paths.headroom_dir).unwrap();
    let world = Arc::new(World {
        root,
        paths,
        clock: AtomicU64::new(1_000_000),
        alive: Mutex::new(HashSet::from([DOOR, LAUNCH, OTHER_LAUNCH, ELSEWHERE])),
        reads: Mutex::default(),
        during_read: Mutex::default(),
        spawns: AtomicU64::new(0),
        spawn_fails,
        logs: Mutex::default(),
    });
    let (now, spawn, among, log) = (
        Arc::clone(&world),
        Arc::clone(&world),
        Arc::clone(&world),
        Arc::clone(&world),
    );
    #[allow(clippy::cast_precision_loss)]
    let now_ms = move || now.clock.load(Ordering::SeqCst) as f64;
    let keeper = HeadroomKeeper::new(HeadroomKeeperPorts {
        paths: world.paths.clone(),
        own_pid: DOOR,
        fs: Arc::new(RealDoorFs),
        now_ms: Arc::new(now_ms),
        spawn_supervisor: Arc::new(move |_| {
            spawn.spawns.fetch_add(1, Ordering::SeqCst);
            if spawn.spawn_fails {
                return Err(io::Error::other("no such program"));
            }
            Ok(SUPERVISOR)
        }),
        running_among: Arc::new(move |pids| {
            among.reads.lock().unwrap().push(pids.clone());
            let alive = among.alive.lock().unwrap().clone();
            let step = among.during_read.lock().unwrap().take();
            if let Some(step) = step {
                step(&among);
            }
            Box::pin(async move { pids.into_iter().filter(|p| alive.contains(p)).collect() })
        }),
        log: Arc::new(move |line| log.logs.lock().unwrap().push(line.to_owned())),
    });
    (world, keeper)
}

impl World {
    fn register(&self, pid: u32, supervisor_pid: u32) {
        let session = HeadroomSessionRecord {
            pid,
            started_at: 1.0,
            supervisor_pid,
        };
        let dir = Path::new(&self.paths.headroom_sessions_dir);
        write_headroom_session(&RealDoorFs, dir, &session).unwrap();
    }

    fn supervised_by(&self, pid: u32) {
        let state = HeadroomStateRecord {
            supervisor_pid: Some(pid),
            ..HeadroomStateRecord::default()
        };
        let file = Path::new(&self.paths.headroom_state_file);
        write_headroom_state(&RealDoorFs, file, &state).unwrap();
    }

    fn locked_by(&self, pid: u32) {
        let lock = format!("{{\"pid\":{pid},\"at\":0}}\n");
        std::fs::write(&self.paths.headroom_lock_file, lock).unwrap();
    }

    fn is_locked(&self) -> bool {
        Path::new(&self.paths.headroom_lock_file).exists()
    }

    /// The supervisor each launch is registered against.
    fn registered(&self) -> Vec<(u32, u32)> {
        let dir = Path::new(&self.paths.headroom_sessions_dir);
        let sessions = list_headroom_sessions(&RealDoorFs, dir).unwrap();
        sessions.iter().map(|s| (s.pid, s.supervisor_pid)).collect()
    }

    fn spawned(&self) -> u64 {
        self.spawns.load(Ordering::SeqCst)
    }
}

fn starting(start: SupervisorStart) -> HeadroomKeeperOutcome {
    HeadroomKeeperOutcome::Starting { start, waiting: 1 }
}

#[tokio::test]
async fn a_supervisor_is_started_once_in_a_start_bound_for_launches_whose_own_has_gone() {
    for recorded in [true, false] {
        let (world, keeper) = world(false);
        world.register(LAUNCH, GONE);
        if recorded {
            world.supervised_by(GONE);
        }
        assert_eq!(keeper.tick().await, starting(SupervisorStart::Spawned));
        for _ in 0..3 {
            let waiting = HeadroomKeeperOutcome::BackingOff { waiting: 1 };
            assert_eq!(keeper.tick().await, waiting);
        }
        assert_eq!(world.spawned(), 1);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bound = HEADROOM_START_TIMEOUT_MS as u64;
        world.clock.fetch_add(bound, Ordering::SeqCst);
        assert_eq!(keeper.tick().await, starting(SupervisorStart::Spawned));
        assert_eq!(world.spawned(), 2);
    }
}

#[tokio::test]
async fn nothing_is_started_when_no_live_launch_waits_on_a_supervisor() {
    let (world, keeper) = world(false);
    assert_eq!(keeper.tick().await, HeadroomKeeperOutcome::Idle);
    // One launch has ended, and the other's supervisor is not the recorded one and is running.
    world.supervised_by(GONE);
    world.register(LAUNCH, GONE);
    world.alive.lock().unwrap().remove(&LAUNCH);
    world.register(OTHER_LAUNCH, ELSEWHERE);
    assert_eq!(keeper.tick().await, HeadroomKeeperOutcome::Idle);
    assert_eq!(world.spawned(), 0);
}

#[tokio::test]
async fn launches_are_moved_to_the_supervisor_that_serves_and_the_start_lock_given_up() {
    let (world, keeper) = world(false);
    world.register(LAUNCH, GONE);
    world.register(OTHER_LAUNCH, ELSEWHERE);
    assert_eq!(keeper.tick().await, starting(SupervisorStart::Spawned));
    assert!(world.is_locked());

    world.alive.lock().unwrap().insert(SUPERVISOR);
    world.supervised_by(SUPERVISOR);
    let rebound = vec![LAUNCH];
    let serving = HeadroomKeeperOutcome::Serving { rebound };
    assert_eq!(keeper.tick().await, serving);
    assert_eq!(
        world.registered(),
        [(LAUNCH, SUPERVISOR), (OTHER_LAUNCH, ELSEWHERE)]
    );
    assert!(!world.is_locked());
}

#[tokio::test]
async fn a_start_another_launch_has_begun_is_left_to_it() {
    let (held, keeper) = world(false);
    held.register(LAUNCH, GONE);
    held.locked_by(OTHER_LAUNCH);
    assert_eq!(keeper.tick().await, starting(SupervisorStart::Held));
    assert_eq!(held.spawned(), 0);

    // Taken by a launch nobody had asked about when the processes were read.
    let (during, keeper) = world(false);
    during.register(LAUNCH, GONE);
    *during.during_read.lock().unwrap() = Some(Box::new(|world| world.locked_by(777)));
    assert_eq!(keeper.tick().await, starting(SupervisorStart::Held));
    assert!(during.is_locked());
}

#[tokio::test]
async fn one_read_of_the_processes_decides_a_tick() {
    let (world, keeper) = world(false);
    world.supervised_by(GONE);
    world.register(LAUNCH, ELSEWHERE);
    world.locked_by(OTHER_LAUNCH);
    keeper.tick().await;
    let reads = world.reads.lock().unwrap().clone();
    assert_eq!(reads.len(), 1);
    let mut asked = reads[0].clone();
    asked.sort_unstable();
    assert_eq!(asked, [LAUNCH, OTHER_LAUNCH, GONE, ELSEWHERE]);
}

#[tokio::test]
async fn a_supervisor_that_cannot_be_started_is_reported_with_the_reason() {
    let (world, keeper) = world(true);
    world.register(LAUNCH, GONE);
    let waiting = HeadroomKeeperOutcome::BackingOff { waiting: 1 };
    assert_eq!(keeper.tick().await, waiting);
    let logs = world.logs.lock().unwrap().clone();
    assert_eq!(logs.len(), 1);
    assert!(logs[0].contains("no such program"), "{}", logs[0]);
}
