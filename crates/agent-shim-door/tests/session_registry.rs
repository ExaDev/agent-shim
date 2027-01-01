//! The records launches and doors leave for one another under `frontdoor/`, over real files.

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim_door::provider_route::LocalStateFault;
use agent_shim_door::registry::LiveSessionRegistry;
use agent_shim_door::state::{
    DoorFs, FileFingerprint, FrontDoorDirectRecord, FrontDoorLaunch, FrontDoorSession,
    FsMainLoopRouteStore, MAX_CONTEXT_TEXT_LENGTH, MainLoopRouteStore, RealDoorFs, RouteContext,
    is_session_record_name, list_front_door_direct_records, list_front_door_sessions,
    prune_dead_front_door_sessions, prune_malformed_front_door_direct_files,
    read_front_door_codex_record, remove_front_door_session, write_front_door_codex_home,
    write_front_door_session,
};

const LIVE: u32 = 4242;
const DEAD: u32 = 999;
const GENERATION: &str = "11111111-1111-4111-8111-111111111111";
const LAUNCH: FrontDoorLaunch = FrontDoorLaunch {
    pid: LIVE,
    started_at: 7,
};

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agent-shim-registry-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn register(&self, pid: u32, started_at: u64, token: &str) {
        let session = FrontDoorSession {
            pid,
            started_at,
            token: token.to_owned(),
            supervisor_pid: None,
            session_id: None,
            identity: None,
            models: None,
            config_dir: None,
            claude_version: None,
        };
        write_front_door_session(&RealDoorFs, &self.0, &session).unwrap();
    }

    fn put(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.0.join(name)).ok()
    }

    fn names(&self) -> Vec<String> {
        let mut names = RealDoorFs.readdir(&self.0).unwrap();
        names.sort();
        names
    }

    fn listed(&self) -> Vec<u32> {
        let sessions = list_front_door_sessions(&RealDoorFs, &self.0).unwrap();
        sessions.iter().map(|session| session.pid).collect()
    }

    fn admits(&self, token: &str) -> bool {
        let registry = LiveSessionRegistry::new(Arc::new(RealDoorFs), self.0.clone());
        registry.admits(token).unwrap()
    }

    fn routes(&self) -> FsMainLoopRouteStore {
        FsMainLoopRouteStore::new(Arc::new(RealDoorFs), self.0.clone())
    }

    fn route(&self, launch: FrontDoorLaunch) -> Result<Option<RouteContext>, LocalStateFault> {
        self.routes().read(launch, &|_| {})
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Real files of which the operations on names ending in one suffix fail for want of descriptors.
struct Exhausted(&'static str);

impl Exhausted {
    fn check(&self, path: &Path) -> io::Result<()> {
        if path.to_string_lossy().ends_with(self.0) {
            Err(io::Error::from_raw_os_error(24))
        } else {
            Ok(())
        }
    }
}

impl DoorFs for Exhausted {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        self.check(path)?;
        RealDoorFs.read_file_utf8(path)
    }
    fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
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
        self.check(dir)?;
        RealDoorFs.readdir(dir)
    }
    fn remove_recursive(&self, path: &Path) -> io::Result<()> {
        self.check(path)?;
        RealDoorFs.remove_recursive(path)
    }
    fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
        RealDoorFs.lstat_fingerprint(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        RealDoorFs.is_dir(path)
    }
}

/// A provider's route carrying each fact a route can carry.
fn with_facts() -> RouteContext {
    let mut context = RouteContext::provider("z");
    context.credential = Some("bearer from env Z_TOKEN".to_owned());
    context.requested_model = Some("claude-sonnet-5-5".to_owned());
    context.served_model = Some("glm-5.3-pro".to_owned());
    context.moved_by_override = true;
    context.chosen_provider = Some("m".to_owned());
    context
}

// The registry of launches.

#[test]
fn a_listing_holds_valid_records_only_and_never_their_tokens() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "test-capability");
    dir.put("1.json", "not json");
    dir.put("2.json", r#"{"pid":2,"startedAt":0}"#);
    dir.put("notes.txt", "ignored");
    dir.put("4242.route.json", "{}");
    let sessions = list_front_door_sessions(&RealDoorFs, &dir.0).unwrap();
    assert_eq!(dir.listed(), [LIVE]);
    assert!(!format!("{sessions:?}").contains("test-capability"));
    assert!(dir.admits("test-capability"));
}

#[test]
fn only_a_positive_pid_names_a_registry_record() {
    assert!(is_session_record_name("123.json"));
    for name in ["123.route.json", "0123.json", "0.json", "abc.json", ".json"] {
        assert!(!is_session_record_name(name), "{name}");
    }
}

#[test]
fn a_registry_that_cannot_be_listed_is_not_an_empty_one() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    let exhausted = Exhausted("");
    list_front_door_sessions(&exhausted, &dir.0).unwrap_err();
    list_front_door_direct_records(&exhausted, &dir.0).unwrap_err();
    let absent = dir.0.join("absent");
    assert!(
        list_front_door_sessions(&RealDoorFs, &absent)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn pruning_removes_the_launches_that_were_checked_and_found_dead_and_no_other() {
    let dir = Dir::new();
    dir.register(DEAD, 0, "dead-token");
    let listed = list_front_door_sessions(&RealDoorFs, &dir.0).unwrap();
    // Registered after the listing, so the liveness check never covered it.
    dir.register(LIVE, 1, "late-token");
    let removed = prune_dead_front_door_sessions(&RealDoorFs, &dir.0, &listed, &|_| false);
    assert_eq!(removed, [DEAD]);
    assert_eq!(dir.listed(), [LIVE]);
    assert!(dir.admits("late-token"));
    assert!(!dir.admits("dead-token"));
}

#[test]
fn pruning_removes_the_route_and_facts_of_a_launch_with_no_record() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    dir.put(
        "999.route.json",
        r#"{"version":1,"startedAt":0,"route":{"kind":"anthropic"}}"#,
    );
    dir.put(
        "999.context.json",
        r#"{"version":1,"startedAt":0,"facts":{}}"#,
    );
    let removed = prune_dead_front_door_sessions(&RealDoorFs, &dir.0, &[], &|_| true);
    assert!(removed.is_empty());
    assert_eq!(
        dir.names(),
        ["4242.context.json", "4242.json", "4242.route.json"]
    );
}

#[test]
fn removing_a_launch_takes_all_its_files_and_can_be_repeated() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    remove_front_door_session(&RealDoorFs, &dir.0, LIVE);
    remove_front_door_session(&RealDoorFs, &dir.0, LIVE);
    assert!(dir.names().is_empty());
}

#[cfg(unix)]
#[test]
fn the_registry_and_each_capability_record_are_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = Dir::new();
    let dir = Dir(root.0.join("sessions"));
    dir.register(LIVE, 0, "t");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.0), 0o700);
    assert_eq!(mode(&dir.0.join("4242.json")), 0o600);
}

// A launch's main-loop route, and the facts beside it.

#[test]
fn a_route_is_kept_for_its_launch_only_and_dropped_when_the_pid_registers_again() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "first");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    assert_eq!(dir.route(LAUNCH).unwrap(), Some(with_facts()));
    let later = FrontDoorLaunch {
        started_at: 8,
        ..LAUNCH
    };
    assert_eq!(dir.route(later).unwrap(), None);
    dir.register(LIVE, 8, "second");
    assert_eq!(dir.names(), ["4242.json"]);
}

#[test]
fn the_route_file_holds_the_route_alone_whatever_facts_go_with_it() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    assert_eq!(
        dir.read("4242.route.json").unwrap(),
        "{\"version\":1,\"startedAt\":7,\"route\":{\"kind\":\"provider\",\"provider\":\"z\"}}\n"
    );
    let mut login = RouteContext::anthropic();
    login.credential = Some("identity work login".to_owned());
    dir.routes().write(LAUNCH, &login).unwrap();
    assert_eq!(
        dir.read("4242.route.json").unwrap(),
        "{\"version\":1,\"startedAt\":7,\"route\":{\"kind\":\"anthropic\"}}\n"
    );
    assert_eq!(dir.route(LAUNCH).unwrap(), Some(login));
}

#[test]
fn a_route_without_facts_leaves_none_of_an_earlier_routes_behind() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    let plain = RouteContext::anthropic();

    let stuck = FsMainLoopRouteStore::new(Arc::new(Exhausted("context.json")), dir.0.clone());
    stuck
        .write(LAUNCH, &plain)
        .expect_err("the earlier route's facts are still there");
    assert_eq!(dir.route(LAUNCH).unwrap(), Some(with_facts()));

    dir.routes().write(LAUNCH, &plain).unwrap();
    assert_eq!(dir.read("4242.context.json"), None);
    assert_eq!(dir.route(LAUNCH).unwrap(), Some(plain));
}

#[test]
fn a_fact_that_is_empty_or_over_the_bound_is_refused_and_nothing_written() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    for bad in [String::new(), "a".repeat(MAX_CONTEXT_TEXT_LENGTH + 1)] {
        let mut context = RouteContext::provider("z");
        context.served_model = Some(bad);
        dir.routes().write(LAUNCH, &context).unwrap_err();
        assert_eq!(dir.names(), ["4242.json"]);
    }
    let mut longest = RouteContext::provider("z");
    longest.served_model = Some("a".repeat(MAX_CONTEXT_TEXT_LENGTH));
    dir.routes().write(LAUNCH, &longest).unwrap();
    assert_eq!(dir.route(LAUNCH).unwrap(), Some(longest));
}

#[test]
fn a_route_file_this_door_cannot_read_is_refused_by_name_and_reason() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    assert_eq!(dir.route(LAUNCH).unwrap(), None);
    let route = r#"{"kind":"provider","provider":"z"}"#;
    let shape = "4242.route.json is not a route file this door reads";
    for (text, reason) in [
        ("not json".to_owned(), "4242.route.json is not JSON"),
        (
            format!(r#"{{"version":2,"startedAt":7,"route":{route}}}"#),
            "written by a newer door",
        ),
        (
            format!(r#"{{"version":100,"startedAt":7,"later":{route}}}"#),
            "written by a newer door",
        ),
        (format!(r#"{{"startedAt":7,"route":{route}}}"#), shape),
        (
            format!(r#"{{"version":1,"startedAt":7,"route":{route},"extra":true}}"#),
            shape,
        ),
        (
            r#"{"version":1,"startedAt":7,"route":{"kind":"provider","provider":""}}"#.to_owned(),
            shape,
        ),
    ] {
        dir.put("4242.route.json", &text);
        match dir.route(LAUNCH) {
            Err(LocalStateFault::Config(detail)) => assert!(detail.contains(reason), "{detail}"),
            other => panic!("{text} read as {other:?}"),
        }
    }
}

#[test]
fn facts_this_door_cannot_use_are_reported_once_and_the_route_used_without_them() {
    let long = "a".repeat(MAX_CONTEXT_TEXT_LENGTH + 1);
    for facts in [
        "not json".to_owned(),
        r#"{"version":1,"startedAt":7,"facts":{"credential":""}}"#.to_owned(),
        format!(r#"{{"version":1,"startedAt":7,"facts":{{"servedModel":"{long}"}}}}"#),
        r#"{"version":1,"startedAt":7,"facts":{"extra":"x"}}"#.to_owned(),
        r#"{"version":2,"startedAt":7,"facts":{}}"#.to_owned(),
    ] {
        let dir = Dir::new();
        dir.register(LIVE, 7, "t");
        let plain = RouteContext::provider("z");
        let store = dir.routes();
        store.write(LAUNCH, &plain).unwrap();
        dir.put("4242.context.json", &facts);
        let lines = RefCell::new(Vec::new());
        let log = |line: &str| lines.borrow_mut().push(line.to_owned());
        assert_eq!(store.read(LAUNCH, &log).unwrap(), Some(plain.clone()));
        assert_eq!(store.read(LAUNCH, &log).unwrap(), Some(plain));
        let lines = lines.into_inner();
        assert_eq!(lines.len(), 1, "{facts}");
        assert!(lines[0].contains("4242.context.json"), "{}", lines[0]);
    }
}

#[test]
fn facts_of_an_earlier_launch_are_not_this_launchs() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    dir.put(
        "4242.context.json",
        r#"{"version":1,"startedAt":6,"facts":{"credential":"stale"}}"#,
    );
    assert_eq!(
        dir.route(LAUNCH).unwrap(),
        Some(RouteContext::provider("z"))
    );
}

#[test]
fn facts_that_cannot_be_read_for_the_moment_are_not_taken_for_none() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    dir.routes().write(LAUNCH, &with_facts()).unwrap();
    for suffix in ["route.json", "context.json"] {
        let store = FsMainLoopRouteStore::new(Arc::new(Exhausted(suffix)), dir.0.clone());
        let read = store.read(LAUNCH, &|_| {});
        assert!(
            matches!(read, Err(LocalStateFault::Transient(_))),
            "{read:?}"
        );
    }
}

#[test]
fn a_rewrite_of_either_file_changes_what_identifies_the_route() {
    let dir = Dir::new();
    dir.register(LIVE, 7, "t");
    let store = dir.routes();
    let identity = || store.identity(LAUNCH, &|_| {});
    assert_eq!(identity(), None);
    store.write(LAUNCH, &RouteContext::provider("z")).unwrap();
    let route = identity().unwrap();
    assert_eq!(identity().as_ref(), Some(&route));
    assert!(route.ends_with("|-"), "{route}");
    store.write(LAUNCH, &with_facts()).unwrap();
    let with = identity().unwrap();
    assert!(!with.ends_with("|-"), "{with}");
    store.write(LAUNCH, &RouteContext::anthropic()).unwrap();
    assert_ne!(identity().unwrap(), route);
}

// The records doors leave.

#[test]
fn a_direct_record_is_read_only_under_a_pid_and_with_a_tcp_port() {
    let dir = Dir::new();
    for name in [
        "0.json",
        "0123.json",
        "-5.json",
        "12.json.tmp",
        "99999999999999999999.json",
        "12.json",
    ] {
        dir.put(name, r#"{"directPort":4400}"#);
    }
    dir.put("13.json", r#"{"directPort":65536}"#);
    dir.put("14.json", r#"{"directPort":65535}"#);
    // A directory where a record should be cannot be read, and hides no other record.
    std::fs::create_dir(dir.0.join("15.json")).unwrap();
    let record = |pid, direct_port| FrontDoorDirectRecord { pid, direct_port };
    assert_eq!(
        list_front_door_direct_records(&RealDoorFs, &dir.0).unwrap(),
        [record(12, 4400), record(14, 65535)]
    );
}

#[test]
fn a_record_that_holds_none_and_a_dead_writers_temporary_file_are_removed() {
    let dir = Dir::new();
    dir.put("4242.json", "{ not json");
    dir.put("4243.json", r#"{"directPort":4400}"#);
    dir.put("4243.json.999.tmp", "{");
    dir.put("4243.json.4242.tmp", "{");
    prune_malformed_front_door_direct_files(&RealDoorFs, &dir.0, &|pid| pid == LIVE);
    assert_eq!(dir.names(), ["4243.json", "4243.json.4242.tmp"]);
}

#[test]
fn a_codex_home_is_read_for_its_own_door_with_its_generation_and_an_absolute_path() {
    let dir = Dir::new();
    let read = |pid| read_front_door_codex_record(&RealDoorFs, &dir.0, pid, false).unwrap();
    write_front_door_codex_home(&RealDoorFs, &dir.0, LIVE, "/accounts/first", GENERATION).unwrap();
    write_front_door_codex_home(&RealDoorFs, &dir.0, DEAD, "/accounts/other", GENERATION).unwrap();
    let first = read(LIVE).unwrap();
    assert_eq!(
        (first.codex_home.as_str(), first.generation.as_str()),
        ("/accounts/first", GENERATION)
    );
    assert_eq!(read(DEAD).unwrap().codex_home, "/accounts/other");
    for text in [
        r#"{"codexHome":"/accounts/first"}"#.to_owned(),
        format!(r#"{{"codexHome":"relative-home","generation":"{GENERATION}"}}"#),
        r#"{"codexHome":"/accounts/first","generation":"first"}"#.to_owned(),
    ] {
        dir.put("codex-homes/4242.json", &text);
        assert_eq!(read(LIVE), None, "{text}");
    }
    let unreadable = Exhausted("4242.json");
    assert_eq!(
        read_front_door_codex_record(&unreadable, &dir.0, LIVE, false).unwrap(),
        None
    );
    read_front_door_codex_record(&unreadable, &dir.0, LIVE, true).unwrap_err();
}
