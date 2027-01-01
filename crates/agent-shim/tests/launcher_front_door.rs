//! When a Claude Code launch goes through the front door, what it tells the door, and what the child is given of it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim::launcher::claude::{
    FarmRuntime, FrontDoorLaunchPort, HeadroomLaunchPort, HeadroomLaunchUp, LaunchPlan,
    PrepareLaunchParams, ReleaseFn, SpawnChildPort, prepare_launch, run_launch_plan,
};
use agent_shim::launcher::real_ports::{RealConfigFs, RealCredentialPort, RealFarmFs};
use agent_shim::launcher::{LaunchError, RecordingLogPort};
use agent_shim_core::classify::shipped_map;
use agent_shim_core::launcher_core::catalogue::catalogue_cache_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::system_fault::SystemFault;
use agent_shim_core::version_discovery::{DiscoveredClaudeBinary, VersionSource};
use agent_shim_door::keepers::catalogue_credential_fingerprint;
use agent_shim_door::real_port::RealEnsuredFrontDoor;
use agent_shim_door::state::{
    FrontDoorSessionDetails, FrontDoorState, RealDoorFs, write_front_door_codex_home,
    write_front_door_state,
};
use serde_json::json;

/// The supervisor the door names unless a test says another.
const SERVING: u32 = 4242;

const PROXY: &str = "http://agent-shim:door-token@127.0.0.1:43124";

/// What the door was told at one launch: the certificates the caller trusts already, and the session.
#[derive(Clone, Debug)]
struct Ensured {
    inherited: Option<String>,
    session: Option<FrontDoorSessionDetails>,
}

/// The order the daemons were started and released in.
type Order = Arc<Mutex<Vec<&'static str>>>;

fn release(order: &Order, daemon: &'static str) -> ReleaseFn {
    let order = Arc::clone(order);
    Box::new(move || order.lock().expect("order").push(daemon))
}

struct Door {
    order: Order,
    ensured: Mutex<Vec<Ensured>>,
    warning: Option<String>,
    /// The supervisor that answers now.
    serving: Mutex<u32>,
    /// What happens while the launch waits for the door's catalogues, and what the wait says.
    waiting: Waiting,
    /// Why the door does not start.
    refusal: Option<String>,
}

type Waiting = Box<dyn Fn(&LayoutPaths, &Mutex<u32>) -> Option<String> + Send + Sync>;

impl FrontDoorLaunchPort for Door {
    fn ensure(
        &self,
        _: &LayoutPaths,
        inherited: Option<&str>,
        session: Option<FrontDoorSessionDetails>,
    ) -> Result<(RealEnsuredFrontDoor, ReleaseFn), String> {
        self.order.lock().expect("order").push("frontdoor");
        self.ensured.lock().expect("ensured").push(Ensured {
            inherited: inherited.map(str::to_owned),
            session,
        });
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        let door = RealEnsuredFrontDoor {
            port: 43123,
            connect_port: 43124,
            supervisor_pid: *self.serving.lock().expect("serving"),
            trust_bundle_path: "/bundle.pem".to_owned(),
            trust_warning: self.warning.clone(),
            session_token: "door-token".to_owned(),
        };
        Ok((door, release(&self.order, "frontdoor released")))
    }

    fn wait_for_catalogues(
        &self,
        paths: &LayoutPaths,
        _: u32,
        _: &BTreeMap<String, String>,
        _: &str,
    ) -> Option<String> {
        (self.waiting)(paths, &self.serving)
    }
}

struct Headroom(Order);

impl HeadroomLaunchPort for Headroom {
    fn ensure(
        &self,
        _: &LayoutPaths,
        cwd: &str,
        _: bool,
    ) -> Result<(HeadroomLaunchUp, ReleaseFn), String> {
        self.0.lock().expect("order").push("headroom");
        let up = HeadroomLaunchUp {
            socket_path: "/headroom.sock".to_owned(),
            project_id: cwd.to_owned(),
        };
        Ok((up, release(&self.0, "headroom released")))
    }
}

/// A child that ends at once.
struct Ends;

impl SpawnChildPort for Ends {
    fn spawn_inherit(
        &self,
        _: &str,
        _: &[String],
        _: &BTreeMap<String, String>,
    ) -> Result<i32, LaunchError> {
        Ok(0)
    }
}

/// One launch in a throwaway home that holds the providers `z` and `codex` and no identity.
struct Launch {
    base: PathBuf,
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    door: Door,
    /// Whether the launcher has a front door to start.
    wired: bool,
    version: Option<String>,
    /// Whether the identity has a stored login, and whether it still works; none when the caller cannot tell.
    stored_login: Option<bool>,
    usable_login: Option<bool>,
    asked_usable: AtomicU64,
    log: RecordingLogPort,
}

impl Launch {
    fn new(env: &[(&str, &str)]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "agent-shim-launch-door-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = base.join("state");
        let paths = LayoutPaths::build(&root.to_string_lossy());
        for directory in [
            &base.join("home/.claude"),
            &base.join("cwd"),
            &root.join("providers"),
        ] {
            std::fs::create_dir_all(directory).expect("a directory");
        }
        for (name, provider) in [
            (
                "z",
                r#"{"displayName":"GLM","baseUrl":"https://api.example.test/anthropic","credential":{"sources":[{"literal":"tok"}]}}"#,
            ),
            (
                "codex",
                r#"{"kind":"codex","displayName":"Codex","credential":{"sources":[{"literal":"codex-placeholder"}]}}"#,
            ),
        ] {
            let file = root.join("providers").join(format!("{name}.json"));
            std::fs::write(file, provider).expect("a provider");
        }
        let home = base.join("home").to_string_lossy().into_owned();
        let env = [
            ("HOME", home.as_str()),
            ("AGENT_SHIM_HOME", &paths.root),
            ("AGENT_SHIM_QUIET_HOLD", "1"),
        ]
        .iter()
        .chain(env)
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
        Self {
            base,
            paths,
            env,
            door: Door {
                order: Order::default(),
                ensured: Mutex::default(),
                warning: None,
                serving: Mutex::new(SERVING),
                waiting: Box::new(|_, _| None),
                refusal: None,
            },
            stored_login: None,
            usable_login: None,
            asked_usable: AtomicU64::new(0),
            wired: true,
            version: Some("2.1.335".to_owned()),
            log: RecordingLogPort::new(),
        }
    }

    fn home(&self) -> String {
        self.base.join("home").to_string_lossy().into_owned()
    }

    fn prepare(&self, argv: &[&str]) -> Result<LaunchPlan, LaunchError> {
        let farm_fs = RealFarmFs::new();
        let farm = FarmRuntime {
            fs: &farm_fs,
            claude_home: self
                .base
                .join("home/.claude")
                .to_string_lossy()
                .into_owned(),
            home: self.home(),
            cwd: self.base.join("cwd").to_string_lossy().into_owned(),
            branch: None,
            branch_detached: None,
            classification_defaults: shipped_map(),
            classification_overlay: None,
            now_ms: &|| 1_700_000_000_000.0,
            unique_suffix: "door".to_owned(),
            pid: std::process::id(),
            is_running: &|_| false,
            sleep_u64: &|_| {},
            sleep_f64: &|_| {},
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        };
        let headroom = Headroom(Arc::clone(&self.door.order));
        let credentials = RealCredentialPort::with_cache(self.paths.clone(), self.home());
        let stored = self
            .stored_login
            .map(|has| move |_: &str| -> Result<bool, SystemFault> { Ok(has) });
        let argv: Vec<String> = argv.iter().map(|&arg| arg.to_owned()).collect();
        prepare_launch(&PrepareLaunchParams {
            paths: &self.paths,
            fs: &RealConfigFs,
            env: &self.env,
            argv: &argv,
            is_pid_alive: &|_| false,
            log: &self.log,
            resolve_claude_binary: &|_| {
                Ok(DiscoveredClaudeBinary {
                    path: "/usr/local/bin/claude".to_owned(),
                    source: VersionSource::Path,
                    version: self.version.clone(),
                })
            },
            picked_identity: None,
            directory_pinned_identity: None,
            directory_rule_config_profile: None,
            cli_flag_config_profile: None,
            global_default_config_profile: None,
            pools: None,
            farm: Some(&farm),
            names_lock: None,
            frontdoor: self.wired.then_some(&self.door as &dyn FrontDoorLaunchPort),
            headroom: Some(&headroom),
            credentials: Some(&credentials),
            probe_reachability: true,
            allow_missing_config_profile: false,
            update_mode: Some("off"),
            update_hook: None,
            supervised: None,
            hold: None,
            has_stored_login: stored.as_ref().map(|answer| answer as _),
            has_usable_login: Some(&|_, binary| {
                assert_eq!(binary, "/usr/local/bin/claude");
                self.asked_usable.fetch_add(1, Ordering::Relaxed);
                self.usable_login
            }),
            stage_control_plugin: None,
            provider_targets: None,
            session_id_override: None,
        })
    }

    fn write(&self, file: impl AsRef<Path>, text: &str) {
        let file = file.as_ref();
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        std::fs::write(file, text).expect("a file");
    }

    /// Stores the identity `work`.
    fn identify(&self) {
        let file = Path::new(&self.paths.identities_dir).join("work/identity.json");
        self.write(file, r#"{"name":"work"}"#);
    }

    fn base_url(&self, url: &str) {
        let provider = json!({ "displayName": "GLM", "baseUrl": url, "connectTimeoutMs": 2000, "credential": { "sources": [{ "literal": "tok" }] } });
        let file = Path::new(&self.paths.providers_dir).join("z.json");
        self.write(file, &provider.to_string());
    }

    fn times_started(&self) -> usize {
        self.door.ensured.lock().expect("ensured").len()
    }

    fn order(&self) -> Vec<&'static str> {
        self.door.order.lock().expect("order").clone()
    }

    /// What the door was told, at a launch that asks for it once.
    fn told(&self) -> Ensured {
        let ensured = self.door.ensured.lock().expect("ensured");
        assert_eq!(ensured.len(), 1, "{ensured:?}");
        ensured[0].clone()
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn of<'a>(plan: &'a LaunchPlan, name: &str) -> Option<&'a str> {
    plan.env.get(name).map(String::as_str)
}

#[test]
fn a_provider_session_is_sent_through_the_connect_surface_with_the_provider_named() {
    for (provider, label) in [("codex", "Codex"), ("z", "GLM")] {
        let launch = Launch::new(&[]);
        let plan = launch
            .prepare(&["--provider", provider, "--print"])
            .expect(provider);
        assert_eq!(of(&plan, "ANTHROPIC_BASE_URL"), None, "{provider}");
        assert_eq!(of(&plan, "HTTPS_PROXY"), Some(PROXY), "{provider}");
        // A plain-http server on loopback is reached directly, never sent to the surface in absolute form.
        assert_eq!(of(&plan, "NO_PROXY"), Some("127.0.0.1,localhost,::1"));
        assert_eq!(
            of(&plan, "ANTHROPIC_AUTH_TOKEN"),
            Some("agent-shim-provider-session")
        );
        assert_eq!(of(&plan, "AGENT_SHIM_PROVIDER"), Some(label));
        assert_eq!(of(&plan, "NODE_EXTRA_CA_CERTS"), Some("/bundle.pem"));
        let session = launch.told().session.expect("a session").session_id;
        assert_eq!(
            of(&plan, "ANTHROPIC_CUSTOM_HEADERS"),
            Some(
                format!("x-agent-shim-session: {session}\nx-agent-shim-auth: door-token\nx-agent-shim-provider: {provider}")
                    .as_str()
            )
        );
        assert_eq!(launch.order(), ["frontdoor"]);
        run_launch_plan(plan, &Ends).expect("the child ran");
        assert_eq!(launch.order(), ["frontdoor", "frontdoor released"]);
    }
}

#[test]
fn the_door_is_told_the_configuration_directory_the_child_runs_with() {
    for given in [Some("/custom/config"), None] {
        let env: Vec<(&str, &str)> = given
            .iter()
            .map(|&directory| ("CLAUDE_CONFIG_DIR", directory))
            .collect();
        let launch = Launch::new(&env);
        launch.prepare(&["--provider", "z"]).expect("a launch");
        let default = Path::new(&launch.home()).join(".claude");
        let expected = given.map_or_else(|| default.to_string_lossy().into_owned(), str::to_owned);
        let session = launch.told().session.expect("a session");
        assert_eq!(session.config_dir, Some(expected));
    }
}

#[test]
fn the_door_is_told_the_version_of_claude_code_only_when_it_is_known() {
    for version in [Some("2.1.335".to_owned()), None] {
        let mut launch = Launch::new(&[]);
        launch.version.clone_from(&version);
        launch.prepare(&["--provider", "z"]).expect("a launch");
        let session = launch.told().session.expect("a session");
        assert_eq!(session.claude_version, version);
    }
}

#[test]
fn the_door_is_handed_the_callers_own_certificates_and_says_why_it_dropped_them() {
    let dropped = "agent-shim: NODE_EXTRA_CA_CERTS names /corp.pem, which could not be read";
    let mut launch = Launch::new(&[("NODE_EXTRA_CA_CERTS", "/corp.pem")]);
    launch.door.warning = Some(dropped.to_owned());
    let plan = launch.prepare(&["--provider", "z"]).expect("a launch");
    assert_eq!(launch.told().inherited.as_deref(), Some("/corp.pem"));
    assert_eq!(of(&plan, "NODE_EXTRA_CA_CERTS"), Some("/bundle.pem"));
    assert!(launch.log.warnings().contains(&dropped.to_owned()));
}

#[test]
fn the_door_is_started_before_headroom_whose_allowlist_must_admit_it() {
    let launch = Launch::new(&[("AGENT_SHIM_HEADROOM", "1")]);
    let plan = launch.prepare(&["--provider", "codex"]).expect("a launch");
    assert_eq!(launch.order(), ["frontdoor", "headroom"]);
    assert_eq!(of(&plan, "ANTHROPIC_BASE_URL"), None);
    let headers = of(&plan, "ANTHROPIC_CUSTOM_HEADERS").expect("headers");
    assert!(headers.contains("x-agent-shim-headroom: 1"), "{headers}");
    // The door decides where headroom forwards, so the child names no upstream for it.
    assert!(!headers.contains("x-headroom-base-url"), "{headers}");
}

#[test]
fn a_plain_launch_goes_through_the_door_by_default_and_when_tracking_is_asked_for() {
    for (argv, env) in [
        (&["--print"][..], &[][..]),
        (&["--track-usage", "--print"], &[]),
        (&["--print"], &[("AGENT_SHIM_TRACK_USAGE", "1")]),
    ] {
        let launch = Launch::new(env);
        let plan = launch.prepare(argv).expect("a launch");
        launch.told();
        assert_eq!(of(&plan, "HTTPS_PROXY"), Some(PROXY), "{argv:?} {env:?}");
        assert_eq!(of(&plan, "ANTHROPIC_BASE_URL"), None, "{argv:?} {env:?}");
        let rows = launch.log.report_rows.lock().expect("rows");
        let told = rows.iter().any(|row| {
            row.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("OAuth via CONNECT"))
        });
        assert!(told, "{argv:?} {env:?}");
    }
}

#[test]
fn a_launch_that_opts_out_of_tracking_never_touches_the_door() {
    for env in [&[][..], &[("AGENT_SHIM_TRACK_USAGE", "1")]] {
        let launch = Launch::new(env);
        let plan = launch
            .prepare(&["--no-track-usage", "--print"])
            .expect("a launch");
        assert_eq!(launch.order(), [""; 0], "{env:?}");
        assert_eq!(of(&plan, "HTTPS_PROXY"), None, "{env:?}");
        assert_eq!(of(&plan, "ANTHROPIC_BASE_URL"), None, "{env:?}");
    }
}

#[test]
fn a_launch_that_needs_the_door_is_refused_by_a_launcher_without_one() {
    for argv in [&["--provider", "codex"][..], &["--print"]] {
        let mut launch = Launch::new(&[]);
        launch.wired = false;
        let refused = launch.prepare(argv).expect_err("no front door");
        assert_eq!(refused.exit_code(), 1, "{argv:?}");
        let errors = launch.log.errors();
        assert!(
            errors
                .first()
                .is_some_and(|error| error.contains("front-door")),
            "{argv:?}: {errors:?}"
        );
    }
}

/// Records `supervisor` as the serving door, as it does itself once it is up.
fn record(paths: &LayoutPaths, supervisor: u32) {
    let state = FrontDoorState {
        supervisor_pid: Some(supervisor),
        port: Some(43123),
        ..FrontDoorState::default()
    };
    let file = Path::new(&paths.frontdoor_state_file);
    write_front_door_state(&RealDoorFs, file, &state).expect("a state");
}

/// Hands the serving over to `supervisor`, which keeps a Codex list of one model fetched for its own login.
fn succeed(paths: &LayoutPaths, serving: &Mutex<u32>, supervisor: u32) {
    const GENERATION: &str = "10000000-0000-4000-8000-000000000001";
    *serving.lock().expect("serving") = supervisor;
    record(paths, supervisor);
    let home = Path::new(&paths.root).join("successor-codex");
    let door = Path::new(&paths.frontdoor_dir);
    write_front_door_codex_home(
        &RealDoorFs,
        door,
        supervisor,
        &home.to_string_lossy(),
        GENERATION,
    )
    .expect("a door record");
    let login = json!({ "tokens": { "access_token": "token", "account_id": "workspace" } });
    let account = catalogue_credential_fingerprint(true, "token", Some("workspace"));
    let list = json!({ "fetchedAt": 1, "url": "https://example.test", "models": [{ "id": "successor-model" }], "credentialFingerprint": account, "supervisorPid": supervisor });
    let cache = catalogue_cache_path(
        &paths.catalogue_dir,
        "codex",
        Some((supervisor, GENERATION)),
    );
    for (file, text) in [
        (home.join("auth.json"), login),
        (PathBuf::from(cache), list),
    ] {
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        std::fs::write(file, text.to_string()).expect("a file");
    }
}

#[test]
fn a_door_that_changes_while_its_lists_are_waited_for_is_asked_again_and_its_lists_used() {
    let mut launch = Launch::new(&[]);
    let successor = std::process::id();
    launch.door.waiting = Box::new(move |paths, serving| {
        succeed(paths, serving, successor);
        Some("The front door changed while waiting for provider catalogues".to_owned())
    });
    let plan = launch
        .prepare(&["--provider", "codex", "--print"])
        .expect("a plan");
    assert_eq!(launch.times_started(), 2);
    assert!(
        plan.args.join(" ").contains("successor-model"),
        "{:?}",
        plan.args
    );
    assert!(
        launch
            .log
            .warnings()
            .iter()
            .any(|line| line.contains("The front door changed")),
        "{:?}",
        launch.log.warnings()
    );
}

#[test]
fn a_door_that_changed_before_its_lists_were_waited_for_is_asked_again() {
    let mut launch = Launch::new(&[]);
    let successor = SERVING + 1;
    record(&launch.paths, successor);
    launch.door.waiting = Box::new(move |_, serving| {
        *serving.lock().expect("serving") = successor;
        None
    });
    launch
        .prepare(&["--track-usage", "--print"])
        .expect("a plan");
    assert_eq!(launch.times_started(), 2);
}

#[test]
fn a_record_of_the_door_that_cannot_be_read_names_no_successor() {
    let launch = Launch::new(&[]);
    std::fs::create_dir_all(&launch.paths.frontdoor_state_file).expect("a directory");
    launch
        .prepare(&["--track-usage", "--print"])
        .expect("a plan");
    assert_eq!(launch.times_started(), 1);
}

#[test]
fn a_list_that_was_not_ready_in_time_is_warned_of_and_the_launch_goes_on() {
    let mut launch = Launch::new(&[]);
    launch.door.waiting = Box::new(|_, _| Some("catalogue timed out".to_owned()));
    launch
        .prepare(&["--track-usage", "--print"])
        .expect("a plan");
    assert_eq!(launch.log.warnings(), ["catalogue timed out"]);
    assert_eq!(launch.times_started(), 1);
}

/// An address nothing listens on: one the system just gave out and took back.
fn closed() -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    listener.local_addr().expect("an address")
}

#[test]
fn a_provider_that_accepts_no_connection_is_warned_of_without_its_secrets_and_launched_on() {
    let launch = Launch::new(&[]);
    let address = closed();
    launch.base_url(&format!("http://user:hunter2@{address}/api?key=abc123"));
    launch
        .prepare(&["--provider", "z", "--print"])
        .expect("a plan");
    let warnings = launch.log.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let said = format!("provider z could not connect to http://{address}/api: ");
    assert!(warnings[0].starts_with(&said), "{warnings:?}");
    assert!(!warnings[0].contains("hunter2") && !warnings[0].contains("abc123"));
    assert!(
        !launch
            .log
            .reports()
            .join("\n")
            .contains("could not connect")
    );
}

#[test]
fn a_provider_that_accepts_a_connection_is_not_warned_of() {
    let launch = Launch::new(&[]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = listener.local_addr().expect("an address");
    launch.base_url(&format!("http://{address}/api"));
    launch
        .prepare(&["--provider", "z", "--print"])
        .expect("a plan");
    assert_eq!(launch.log.warnings(), [""; 0]);
}

#[test]
fn a_launch_that_uses_no_provider_or_gets_no_door_says_nothing_of_one() {
    let mut launch = Launch::new(&[]);
    launch.base_url(&format!("http://{}/api", closed()));
    launch
        .prepare(&["--no-provider", "--print"])
        .expect("a plan");
    launch.door.refusal = Some("the door would not start".to_owned());
    assert!(launch.prepare(&["--provider", "z", "--print"]).is_err());
    assert_eq!(launch.log.warnings(), [""; 0]);
}

#[test]
fn remote_control_on_a_provider_launch_follows_the_identitys_stored_login() {
    const OFF: &str = "so Remote Control is off; provider codex runs without it";
    for (stored, usable, note, asked) in [
        (Some(true), Some(true), None, 1),
        (Some(true), None, None, 1),
        (None, None, None, 0),
        (
            Some(false),
            Some(false),
            Some("work has no stored login"),
            0,
        ),
        (
            Some(true),
            Some(false),
            Some("work has a stored login that is no longer usable"),
            1,
        ),
    ] {
        let case = format!("{stored:?} {usable:?}");
        let mut launch = Launch::new(&[]);
        launch.identify();
        launch.stored_login = stored;
        launch.usable_login = usable;
        let plan = launch
            .prepare(&[
                "@work",
                "--provider",
                "codex",
                "--remote-control",
                "--print",
            ])
            .expect(&case);
        let on = plan.args.iter().any(|arg| arg == "--remote-control=");
        assert_eq!(on, note.is_none(), "{case}");
        // With Remote Control on, the child signs in with its own login and presents no placeholder.
        let placeholder = note.map(|_| "agent-shim-provider-session");
        assert_eq!(of(&plan, "ANTHROPIC_AUTH_TOKEN"), placeholder, "{case}");
        let said = launch.log.reports().join("\n");
        assert_eq!(said.contains(OFF), note.is_some(), "{case}: {said}");
        if let Some(note) = note {
            assert!(said.contains(&format!("{note}, {OFF}")), "{case}: {said}");
        }
        assert_eq!(launch.asked_usable.load(Ordering::Relaxed), asked, "{case}");
    }
}

#[test]
fn a_login_is_not_asked_after_when_remote_control_or_a_provider_is_not() {
    let mut launch = Launch::new(&[]);
    launch.identify();
    launch.stored_login = Some(false);
    let plan = launch
        .prepare(&["@work", "--provider", "codex", "--print"])
        .expect("a plan");
    assert_eq!(
        of(&plan, "ANTHROPIC_AUTH_TOKEN"),
        Some("agent-shim-provider-session")
    );
    assert!(!launch.log.reports().join("\n").contains("no stored login"));
    drop(plan);

    let plan = launch
        .prepare(&["@work", "--remote-control", "--print"])
        .expect("a plan");
    assert!(plan.args.iter().any(|arg| arg == "--remote-control="));
}
