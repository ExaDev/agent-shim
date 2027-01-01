//! How long a launch waits for the model lists the serving door fetches, what it warns of, and what every reader of a stored list does with a file it cannot read.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::launcher_core::catalogue::{
    CATALOGUE_REFRESH_DEADLINE_MS, CATALOGUE_REFRESH_TIMEOUT_MS, CATALOGUE_RETRY_MS,
    catalogue_cache_path, catalogue_settings_fingerprint, catalogue_settings_path,
    catalogue_settings_text,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::capture::{
    declare_this_process_the_front_door, reset_front_door_declaration_for_tests,
};
use agent_shim_door::keepers::{
    CatalogueFailureMeta, CatalogueKeeper, CatalogueKeeperDeps, CatalogueOwner, CatalogueRunStatus,
    RefreshError, catalogue_credential_fingerprint, catalogue_failure_file, catalogue_status_file,
    catalogue_status_publisher, keeper_catalogue_readers, read_catalogue_failure,
    read_catalogue_status, write_catalogue_failure_reason, write_catalogue_status,
};
use agent_shim_door::provider_route::CachingCatalogueModels;
use agent_shim_door::real_port::{CatalogueWaitPorts, wait_for_catalogues_with};
use agent_shim_door::state::{
    DoorFs, FrontDoorState, RealDoorFs, write_front_door_codex_home, write_front_door_state,
};
use agent_shim_net::probe::ListenerVerdict;
use serde_json::{Value, json};

const GENERATION: &str = "10000000-0000-4000-8000-000000000001";
const PORT: u16 = 4100;
const NOW: f64 = 4_000_000_000_000.0;
const FAILED: CatalogueRunStatus = CatalogueRunStatus::Failed;
const HOUR_OF_POLLS: usize = 36_000;

/// A door other than this process.
fn door() -> u32 {
    std::process::id() + 1
}

fn owner() -> CatalogueOwner {
    CatalogueOwner {
        pid: door(),
        generation: GENERATION.to_owned(),
    }
}

fn http() -> Value {
    json!({ "displayName": "HTTP", "baseUrl": "https://example.test", "credential": { "sources": [{ "env": "TOKEN" }] }, "catalogue": { "tier": "sonnet" } })
}

fn codex() -> Value {
    json!({ "kind": "codex", "displayName": "Codex", "credential": { "sources": [{ "env": "TOKEN" }] } })
}

fn account() -> String {
    catalogue_credential_fingerprint(true, "token", Some("workspace"))
}

/// A state root with a serving door, and a launch over it whose clocks and refusals the test sets.
struct World {
    root: PathBuf,
    paths: LayoutPaths,
    now: Cell<f64>,
    monotonic: Cell<f64>,
    polls: Cell<usize>,
    requests: RefCell<Vec<(u16, String, String)>>,
    refusal: Option<String>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl World {
    fn new(providers: &[(&str, Value)]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let next = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("as-wait-{}-{next}", std::process::id()));
        let paths = LayoutPaths::build(&root.join("state").to_string_lossy());
        for dir in [
            &paths.providers_dir,
            &paths.catalogue_dir,
            &paths.frontdoor_dir,
        ] {
            std::fs::create_dir_all(dir).expect("a directory");
        }
        let world = Self {
            root,
            paths,
            now: Cell::new(NOW),
            monotonic: Cell::new(0.0),
            polls: Cell::new(0),
            requests: RefCell::default(),
            refusal: None,
        };
        for (name, provider) in providers {
            world.define(name, provider);
        }
        world.write(
            Path::new(&world.paths.frontdoor_control_token_file),
            "a-token\n",
        );
        world.write(
            Path::new(&world.paths.frontdoor_ca_cert_file),
            "a-certificate",
        );
        world.login(r#"{"tokens":{"access_token":"token","account_id":"workspace"}}"#);
        write_front_door_codex_home(
            &RealDoorFs,
            Path::new(&world.paths.frontdoor_dir),
            door(),
            &world.codex_home().to_string_lossy(),
            GENERATION,
        )
        .expect("a door record");
        world.serving(door());
        world
    }

    fn write(&self, file: &Path, text: &str) {
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        std::fs::write(file, text).expect("a file");
    }

    fn define(&self, name: &str, provider: &Value) {
        let file = Path::new(&self.paths.providers_dir).join(format!("{name}.json"));
        self.write(&file, &provider.to_string());
    }

    fn codex_home(&self) -> PathBuf {
        self.root.join("codex")
    }

    fn login(&self, text: &str) {
        self.write(&self.codex_home().join("auth.json"), text);
    }

    fn serving(&self, pid: u32) {
        let state = FrontDoorState {
            supervisor_pid: Some(pid),
            port: Some(PORT),
            ..FrontDoorState::default()
        };
        write_front_door_state(
            &RealDoorFs,
            Path::new(&self.paths.frontdoor_state_file),
            &state,
        )
        .expect("a state");
    }

    fn list_file(&self, name: &str) -> PathBuf {
        PathBuf::from(catalogue_cache_path(&self.paths.catalogue_dir, name, None))
    }

    fn digest_file(&self, name: &str) -> PathBuf {
        PathBuf::from(catalogue_settings_path(&self.paths.catalogue_dir, name))
    }

    /// Stores a list of `name` fetched now, with the digest of `settings`.
    fn store(&self, name: &str, settings: Option<&str>) {
        let now = self.now.get();
        let list = json!({ "fetchedAt": now, "url": "https://example.test/v1/models", "models": [{ "id": format!("{name}-served") }] });
        self.write(&self.list_file(name), &list.to_string());
        if let Some(settings) = settings {
            let digest = catalogue_settings_text(settings, now);
            self.write(&self.digest_file(name), &digest);
        }
    }

    fn store_current(&self, name: &str) {
        self.store(name, Some(&catalogue_settings_fingerprint(&http())));
    }

    fn store_codex(&self, name: &str) {
        let list = json!({ "fetchedAt": self.now.get(), "url": "https://example.test", "models": [{ "id": "gpt" }], "credentialFingerprint": account(), "supervisorPid": door() });
        let file =
            catalogue_cache_path(&self.paths.catalogue_dir, name, Some((door(), GENERATION)));
        self.write(Path::new(&file), &list.to_string());
    }

    fn failed(&self, name: &str, account: Option<&str>, at: Option<f64>) {
        write_catalogue_status(
            &RealDoorFs,
            &self.paths,
            &owner(),
            name,
            FAILED,
            account,
            at,
        )
        .expect("a status");
    }

    fn failure(&self, name: &str, settings: Option<String>) {
        let failure = CatalogueFailureMeta {
            redirected: false,
            settings,
        };
        write_catalogue_failure_reason(
            &RealDoorFs,
            &self.paths,
            &owner(),
            name,
            Some("no catalogue: status 500"),
            &failure,
        )
        .expect("a failure");
    }

    /// A launch's wait, with `poll` run at each sleep: how often it slept, and what it warned of.
    fn wait(&self, poll: impl Fn(usize)) -> (usize, Option<String>) {
        self.polls.set(0);
        let sleep = |_| {
            self.polls.set(self.polls.get() + 1);
            assert!(self.polls.get() < HOUR_OF_POLLS, "the wait never ends");
            poll(self.polls.get());
        };
        let request = |port: u16, cert: &str, token: &str| {
            self.requests
                .borrow_mut()
                .push((port, cert.to_owned(), token.to_owned()));
            match &self.refusal {
                Some(reason) => ListenerVerdict::Failed {
                    reason: reason.clone(),
                },
                None => ListenerVerdict::Ok,
            }
        };
        let ports = CatalogueWaitPorts {
            now_ms: &|| self.now.get(),
            monotonic_ms: &|| self.monotonic.get(),
            sleep: &sleep,
            request_refresh: &request,
        };
        let warning =
            wait_for_catalogues_with(&self.paths, door(), &BTreeMap::new(), &self.root, &ports);
        (self.polls.get(), warning)
    }

    fn pass(&self, ms: f64) {
        self.now.set(self.now.get() + ms);
        self.monotonic.set(self.monotonic.get() + ms);
    }
}

#[test]
fn a_launch_waits_for_nothing_it_has_or_nobody_fetches() {
    let mut plain = http();
    plain
        .as_object_mut()
        .expect("an object")
        .remove("catalogue");
    let router = json!({ "kind": "router", "displayName": "R" });
    let world = World::new(&[
        ("plain", plain),
        ("router", router),
        ("h", http()),
        ("c", codex()),
    ]);
    world.store_current("h");
    world.store_codex("c");
    // A failure left from when it had a list to fetch is none of the launch's.
    world.failed("plain", None, Some(NOW));
    assert_eq!(world.wait(|_| panic!("unexpected wait")), (0, None));
    assert!(world.requests.borrow().is_empty());
}

#[test]
fn a_launch_asks_once_and_waits_until_a_usable_list_is_stored() {
    for stored in ["nothing", "another", "no digest"] {
        let world = World::new(&[("h", http())]);
        match stored {
            "another" => world.store("h", Some("settings-of-another-server")),
            "no digest" => world.store("h", None),
            _ => {}
        }
        let (polls, warning) = world.wait(|poll| {
            if poll == 3 {
                world.store_current("h");
            }
        });
        assert_eq!((polls, warning), (3, None), "{stored}");
        let asked = (PORT, "a-certificate".to_owned(), "a-token".to_owned());
        assert_eq!(*world.requests.borrow(), [asked]);
    }
}

#[test]
fn a_launch_waits_as_long_as_the_door_lets_a_refresh_run_and_no_longer() {
    let world = World::new(&[("h", http())]);
    let half = CATALOGUE_REFRESH_TIMEOUT_MS as f64 / 2.0;
    let slow = world.wait(|poll| {
        world.pass(half);
        if poll == 3 {
            world.store_current("h");
        }
    });
    assert_eq!(slow, (3, None));

    let world = World::new(&[("h", http())]);
    let third = CATALOGUE_REFRESH_DEADLINE_MS as f64 / 3.0;
    // The wall clock standing still, or stepping forward by itself, is no part of the bound.
    let late = world.wait(|_| world.monotonic.set(world.monotonic.get() + third));
    let timed_out = "Timed out waiting for provider catalogues";
    assert_eq!(late, (3, Some(timed_out.to_owned())));
    let world = World::new(&[("h", http())]);
    let stepped = world.wait(|poll| {
        world
            .now
            .set(world.now.get() + 2.0 * CATALOGUE_REFRESH_TIMEOUT_MS as f64);
        if poll == 3 {
            world.store_current("h");
        }
    });
    assert_eq!(stepped, (3, None));

    let world = World::new(&[("first", http()), ("second", http())]);
    world.failed("second", None, Some(NOW));
    let (_, warning) = world.wait(|_| world.pass(CATALOGUE_RETRY_MS / 2.0));
    assert_eq!(
        warning.as_deref(),
        Some("Catalogue refresh failed for second; Timed out waiting for provider catalogues")
    );
}

#[test]
fn a_door_that_cannot_be_asked_ends_the_wait_with_its_reason() {
    let material = "The serving front door's catalogue control material is unavailable";
    let certificate = "The serving front door's catalogue certificate is unavailable";
    let world = World::new(&[("h", http())]);
    std::fs::remove_file(&world.paths.frontdoor_ca_cert_file).expect("removed");
    assert_eq!(world.wait(|_| ()), (0, Some(certificate.to_owned())));
    world.write(Path::new(&world.paths.frontdoor_control_token_file), " \n");
    assert_eq!(world.wait(|_| ()), (0, Some(material.to_owned())));
    std::fs::remove_file(&world.paths.frontdoor_control_token_file).expect("removed");
    assert_eq!(world.wait(|_| ()), (0, Some(material.to_owned())));

    let mut world = World::new(&[("h", http())]);
    world.refusal = Some("control refused".to_owned());
    let refused = "The front door refused a catalogue refresh: control refused";
    assert_eq!(world.wait(|_| ()), (0, Some(refused.to_owned())));
    world.refusal = None;
    world.serving(door() + 1);
    assert_eq!(world.wait(|_| ()), (0, Some(material.to_owned())));

    let world = World::new(&[("h", http())]);
    let changed = world.wait(|_| {
        world.serving(door() + 1);
        world.store_current("h");
    });
    let reason = "The front door changed while waiting for provider catalogues";
    assert_eq!(changed, (1, Some(reason.to_owned())));
}

/// How old a recorded failure is, and whether a launch takes it as final.
const AGES: [(Option<f64>, bool); 5] = [
    (Some(0.0), true),
    (Some(CATALOGUE_RETRY_MS - 1.0), true),
    (Some(CATALOGUE_RETRY_MS), false),
    (Some(-1.0), false),
    (None, false),
];

#[test]
fn a_recent_failure_is_reported_and_not_waited_for() {
    for (age, is_final) in AGES {
        let world = World::new(&[("h", http()), ("c", codex())]);
        world.failed("h", None, age.map(|age| NOW - age));
        world.failed("c", Some(&account()), age.map(|age| NOW - age));
        let (polls, warning) = world.wait(|_| {
            world.store_current("h");
            world.store_codex("c");
        });
        let both = "Catalogue refresh failed for c; Catalogue refresh failed for h";
        assert_eq!(polls, usize::from(!is_final), "{age:?}");
        assert_eq!(warning.as_deref(), is_final.then_some(both), "{age:?}");
    }
}

#[test]
fn a_failure_is_final_only_under_the_settings_and_the_account_it_happened_for() {
    let current = catalogue_settings_fingerprint(&http());
    for (recorded, polls) in [
        (Some(current), 0),
        (None, 0),
        (Some("before".to_owned()), 1),
    ] {
        let world = World::new(&[("h", http())]);
        world.failed("h", None, Some(NOW));
        world.failure("h", recorded);
        let (waited, warning) = world.wait(|_| world.store_current("h"));
        assert_eq!(waited, polls);
        assert_eq!(warning.is_some(), polls == 0);
    }

    // No login, and a failure recorded for none.
    let world = World::new(&[("c", codex())]);
    std::fs::remove_file(world.codex_home().join("auth.json")).expect("removed");
    world.failed("c", None, Some(NOW));
    let reason = "Catalogue refresh failed for c";
    assert_eq!(world.wait(|_| ()), (0, Some(reason.to_owned())));
    // The same failure says nothing of an account signed in since.
    world.login(r#"{"tokens":{"access_token":"token","account_id":"workspace"}}"#);
    assert_eq!(world.wait(|_| world.store_codex("c")), (1, None));
}

#[test]
fn a_warning_is_dropped_once_its_provider_recovers() {
    let world = World::new(&[("first", http()), ("second", http())]);
    world.failed("first", None, Some(NOW));
    let recovered = world.wait(|_| {
        world.store_current("first");
        world.store_current("second");
        let ready = CatalogueRunStatus::Ready;
        write_catalogue_status(
            &RealDoorFs,
            &world.paths,
            &owner(),
            "first",
            ready,
            None,
            Some(NOW),
        )
        .expect("a status");
    });
    assert_eq!(recovered, (1, None));
}

#[test]
fn a_codex_login_that_is_no_login_is_reported_while_others_are_waited_for() {
    let world = World::new(&[("a", codex()), ("z", http())]);
    world.login("not json");
    let (polls, warning) = world.wait(|_| world.store_current("z"));
    assert_eq!(polls, 1);
    let reason = "Cannot read catalogue credentials for a: invalid Codex login file";
    assert_eq!(warning.as_deref(), Some(reason));
}

/// Makes `file` unreadable each way a file can be, and says what code names it. A process every file is readable to has one way fewer.
fn break_file(file: &Path, code: &str) -> bool {
    if code == "EACCES" {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o000)).expect("a mode");
        return std::fs::read(file).is_err();
    }
    std::fs::remove_file(file).expect("removed");
    if code == "EISDIR" {
        std::fs::create_dir(file).expect("a directory");
    } else {
        symlink(file, file).expect("a link");
    }
    true
}

type Lines = Arc<Mutex<Vec<String>>>;

const FAULTS: [&str; 3] = ["EACCES", "EISDIR", "ELOOP"];

/// The keeper as the door builds it over real files, every refresh ending as `outcome`.
fn keeper(
    world: &World,
    providers: &[(&str, Value)],
    outcome: Result<(), &'static str>,
) -> (CatalogueKeeper, Lines, Lines) {
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let home = world.codex_home().to_string_lossy().into_owned();
    let (read_cache, read_settings, fingerprint) = keeper_catalogue_readers(
        Arc::clone(&fs),
        world.paths.clone(),
        owner(),
        BTreeMap::from([("CODEX_HOME".to_owned(), home)]),
        world.root.to_string_lossy().into_owned(),
    );
    let listed: Vec<(String, Value)> = (providers.iter())
        .map(|(name, provider)| ((*name).to_owned(), provider.clone()))
        .collect();
    let (refreshed, log) = (Arc::new(Mutex::default()), Arc::new(Mutex::default()));
    let (refreshing, logging): (Lines, Lines) = (Arc::clone(&refreshed), Arc::clone(&log));
    let publisher = catalogue_status_publisher(fs, world.paths.clone(), owner(), Arc::new(|| NOW));
    let keeper = CatalogueKeeper::new(CatalogueKeeperDeps {
        supervisor_pid: door(),
        providers: Arc::new(move || Ok(listed.clone())),
        read_cache,
        read_settings,
        refresh: Arc::new(move |name| {
            refreshing.lock().expect("names").push(name);
            Box::pin(async move {
                outcome.map_err(|message| RefreshError {
                    message: message.to_owned(),
                    redirected: false,
                })
            })
        }),
        credential_fingerprint: Some(fingerprint),
        now_ms: Arc::new(|| NOW),
        log: Arc::new(move |line| logging.lock().expect("lines").push(line.to_owned())),
        publish_status: Some(publisher),
    });
    (keeper, refreshed, log)
}

#[tokio::test]
async fn a_stored_list_that_cannot_be_read_is_one_providers_fault_to_every_reader() {
    for code in FAULTS {
        for digest in [false, true] {
            let world = World::new(&[("bad", http()), ("good", http())]);
            world.store_current("bad");
            world.store_current("good");
            let file = if digest {
                world.digest_file("bad")
            } else {
                world.list_file("bad")
            };
            if !break_file(&file, code) {
                continue;
            }

            let models = CachingCatalogueModels::new(
                Arc::new(RealDoorFs),
                PathBuf::from(&world.paths.catalogue_dir),
            );
            let good = models.read_models("good", &http()).expect("a list");
            assert_eq!(good[0].id, "good-served");
            assert!(models.read_models("bad", &http()).is_err(), "{code}");

            std::fs::remove_file(world.list_file("good")).expect("removed");
            let providers = [("bad", http()), ("good", http())];
            let (keeper, refreshed, log) = keeper(&world, &providers, Ok(()));
            keeper.tick_and_wait().await;
            assert_eq!(*refreshed.lock().expect("names"), ["good"]);
            assert_eq!(keeper.status("bad"), Some(FAILED));
            let line = format!("catalogue files of provider bad cannot be read ({code})");
            assert_eq!(*log.lock().expect("lines"), [line]);

            // To a launch the file is no list, so it waits for the refresh that replaces it.
            let _ = std::fs::remove_file(catalogue_status_file(&world.paths, &owner(), "bad"));
            world.store_current("good");
            let waited = world.wait(|_| {
                let _ = std::fs::remove_dir(&file);
                let _ = std::fs::remove_file(&file);
                world.store_current("bad");
            });
            assert_eq!(waited, (1, None), "{code}");
        }
    }
}

#[test]
fn a_refresh_record_that_cannot_be_read_is_no_record() {
    for code in FAULTS {
        let world = World::new(&[]);
        for name in ["bad", "good"] {
            world.failed(name, None, Some(NOW));
            world.failure(name, None);
        }
        let status = catalogue_status_file(&world.paths, &owner(), "bad");
        let failure = catalogue_failure_file(&world.paths, &owner(), "bad");
        if !break_file(&status, code) || !break_file(&failure, code) {
            continue;
        }
        let read = |name: &str| {
            let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
            (
                read_catalogue_status(Arc::clone(&fs), &world.paths, &owner(), name).is_some(),
                read_catalogue_failure(fs, &world.paths, &owner(), name).is_some(),
            )
        };
        assert_eq!(read("bad"), (false, false), "{code}");
        assert_eq!(read("good"), (true, true));
    }
}

#[tokio::test]
async fn a_codex_login_that_cannot_be_read_is_named_by_its_fault_and_not_waited_for() {
    for code in FAULTS {
        let world = World::new(&[("c", codex())]);
        world.store_codex("c");
        if !break_file(&world.codex_home().join("auth.json"), code) {
            continue;
        }
        let providers = [("c", codex()), ("good", http())];
        let (keeper, refreshed, log) = keeper(&world, &providers, Ok(()));
        keeper.tick_and_wait().await;
        assert_eq!(*refreshed.lock().expect("names"), ["good"]);
        assert_eq!(keeper.status("c"), Some(FAILED));
        let line = format!(
            "catalogue credential for provider c failed: its login cannot be read ({code})"
        );
        assert_eq!(*log.lock().expect("lines"), [line]);
        let warning = format!("Cannot read the catalogue credentials for c ({code})");
        assert_eq!(
            world.wait(|_| panic!("unexpected wait")),
            (0, Some(warning))
        );
    }
}

#[tokio::test]
async fn what_the_keeper_records_of_files_readable_again_is_what_a_launch_reads() {
    let world = World::new(&[("bad", http())]);
    world.store_current("bad");
    let list = world.list_file("bad");
    let kept = std::fs::read(&list).expect("a list");
    let (ready, refreshed, _) = keeper(&world, &[("bad", http())], Ok(()));
    break_file(&list, "EISDIR");
    ready.tick_and_wait().await;
    assert!(world.wait(|_| ()).1.is_some());
    std::fs::remove_dir(&list).expect("removed");
    std::fs::write(&list, kept).expect("a list");
    ready.tick_and_wait().await;
    assert!(refreshed.lock().expect("names").is_empty());
    assert_eq!(world.wait(|_| panic!("unexpected wait")), (0, None));

    let world = World::new(&[("bad", http())]);
    let list = world.list_file("bad");
    let (down, _, _) = keeper(&world, &[("bad", http())], Err("server down"));
    down.tick_and_wait().await;
    std::fs::create_dir(&list).expect("a directory");
    down.tick_and_wait().await;
    std::fs::remove_dir(&list).expect("removed");
    down.tick_and_wait().await;
    let recorded = read_catalogue_failure(Arc::new(RealDoorFs), &world.paths, &owner(), "bad");
    assert_eq!(
        recorded.map(|record| record.reason).as_deref(),
        Some("server down")
    );
    let reason = "Catalogue refresh failed for bad";
    assert_eq!(
        world.wait(|_| panic!("unexpected wait")),
        (0, Some(reason.to_owned()))
    );
}

#[test]
fn the_door_does_not_wait_for_its_own_work() {
    let world = World::new(&[("h", http())]);
    declare_this_process_the_front_door();
    let never = |_| panic!("unexpected wait");
    let ports = CatalogueWaitPorts {
        now_ms: &|| NOW,
        monotonic_ms: &|| 0.0,
        sleep: &never,
        request_refresh: &|_, _, _| panic!("unexpected request"),
    };
    let own = std::process::id();
    let waited = wait_for_catalogues_with(&world.paths, own, &BTreeMap::new(), &world.root, &ports);
    reset_front_door_declaration_for_tests();
    assert_eq!(waited, None);
}
