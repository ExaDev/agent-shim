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
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::version_discovery::{DiscoveredClaudeBinary, VersionSource};
use agent_shim_door::real_port::RealEnsuredFrontDoor;
use agent_shim_door::state::FrontDoorSessionDetails;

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
}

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
        let door = RealEnsuredFrontDoor {
            port: 43123,
            connect_port: 43124,
            supervisor_pid: 4242,
            trust_bundle_path: "/bundle.pem".to_owned(),
            trust_warning: self.warning.clone(),
            session_token: "door-token".to_owned(),
        };
        Ok((door, release(&self.order, "frontdoor released")))
    }

    fn wait_for_catalogues(
        &self,
        _: &LayoutPaths,
        _: u32,
        _: &BTreeMap<String, String>,
        _: &str,
    ) -> Option<String> {
        None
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
            },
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
            probe_reachability: false,
            allow_missing_config_profile: false,
            update_mode: Some("off"),
            update_hook: None,
            supervised: None,
            hold: None,
            has_stored_login: None,
            has_usable_login: None,
            stage_control_plugin: None,
            provider_targets: None,
            session_id_override: None,
        })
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
