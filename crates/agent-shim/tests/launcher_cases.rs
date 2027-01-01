//! What a launch decides from its surroundings: the session it was started from, the pool it names and the quota recorded for it, and what it leaves on disk while it runs.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim::launcher::claude::{
    FarmRuntime, FrontDoorLaunchPort, LaunchPlan, PrepareLaunchParams, ReleaseFn, prepare_launch,
};
use agent_shim::launcher::real_ports::{RealConfigFs, RealCredentialPort, RealFarmFs};
use agent_shim::launcher::{LaunchError, RecordingLogPort};
use agent_shim::supervise::control::real_stage_control_plugin_hook;
use agent_shim_core::classify::shipped_map;
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::claude_session::{ClaudeConversation, SupervisedLaunch};
use agent_shim_core::launcher_core::flags::{HoldKey, HoldOutcome, HoldPort};
use agent_shim_core::launcher_core::report::ReportRow;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::usage::pick::RankPreference;
use agent_shim_core::usage::pool_pick::PoolDefinition;
use agent_shim_core::version_discovery::{DiscoveredClaudeBinary, VersionSource};
use agent_shim_door::real_port::RealEnsuredFrontDoor;
use agent_shim_door::state::FrontDoorSessionDetails;
use serde_json::{Value, json};

const NOW: f64 = 1_700_000_000_000.0;
const MINUTE: f64 = 60_000.0;
const HOUR: f64 = 60.0 * MINUTE;
const DAY: f64 = 24.0 * HOUR;
const TOKEN: &str = "made-up-token-of-work";
const SESSION: &str = "33333333-3333-4333-8333-333333333333";

/// A front door that answers at once, counting how often it is asked.
#[derive(Default)]
struct Door {
    asked: AtomicUsize,
    down: bool,
}

impl FrontDoorLaunchPort for Door {
    fn ensure(
        &self,
        _: &LayoutPaths,
        _: Option<&str>,
        _: Option<FrontDoorSessionDetails>,
    ) -> Result<(RealEnsuredFrontDoor, ReleaseFn), String> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        if self.down {
            return Err("the front door is down".to_owned());
        }
        let door = RealEnsuredFrontDoor {
            port: 43123,
            connect_port: 43124,
            supervisor_pid: 4242,
            trust_bundle_path: "/bundle.pem".to_owned(),
            trust_warning: None,
            session_token: "door-token".to_owned(),
        };
        Ok((door, Box::new(|| {})))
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

#[derive(Debug)]
struct Person {
    watching: bool,
    key: HoldKey,
    slept: Mutex<Vec<u64>>,
    asked: AtomicUsize,
}

impl HoldPort for Person {
    fn attended(&self) -> bool {
        self.watching
    }

    fn sleep(&self, ms: u64) {
        self.slept.lock().expect("slept").push(ms);
    }

    fn wait_for_key(&self) -> HoldKey {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.key
    }
}

fn person(watching: bool, key: HoldKey) -> Arc<Person> {
    Arc::new(Person {
        watching,
        key,
        slept: Mutex::default(),
        asked: AtomicUsize::new(0),
    })
}

/// A throwaway home with the identities `work` and `personal`, a pool of both and the provider `p`.
struct World {
    base: PathBuf,
    paths: LayoutPaths,
    clock: Cell<f64>,
    slept: RefCell<Vec<f64>>,
    pools: BTreeMap<String, PoolDefinition>,
    door: Door,
    person: Option<Arc<Person>>,
    supervised: Option<SupervisedLaunch>,
    picked: Option<&'static str>,
    version: Option<&'static str>,
    log: RefCell<RecordingLogPort>,
}

impl World {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "agent-shim-launch-cases-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let paths = LayoutPaths::build(&base.join("state").to_string_lossy());
        for directory in ["home/.claude", "cwd"] {
            std::fs::create_dir_all(base.join(directory)).expect("a directory");
        }
        let world = Self {
            base,
            paths,
            clock: Cell::new(NOW),
            slept: RefCell::default(),
            pools: BTreeMap::new(),
            door: Door::default(),
            person: None,
            supervised: None,
            picked: None,
            version: Some("2.1.335"),
            log: RefCell::default(),
        }
        .pool("main", &["work", "personal"], RankPreference::Score);
        world.identity("work", json!({}));
        world.identity("personal", json!({}));
        world.provider("p", json!({}));
        world
    }

    fn write(&self, file: impl AsRef<Path>, text: &str) {
        let file = file.as_ref();
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        std::fs::write(file, text).expect("a file");
    }

    /// Stores `name` with the settings in `own` beside its name.
    fn identity(&self, name: &str, mut own: Value) {
        own["name"] = json!(name);
        let file = format!("{}/{name}/identity.json", self.paths.identities_dir);
        self.write(file, &own.to_string());
    }

    fn provider(&self, name: &str, env: Value) {
        let provider = json!({ "displayName": "Example", "baseUrl": "https://api.example.test/anthropic", "credential": { "sources": [{ "literal": "tok" }] }, "env": env });
        let file = format!("{}/{name}.json", self.paths.providers_dir);
        self.write(file, &provider.to_string());
    }

    fn pool(mut self, name: &str, members: &[&str], preference: RankPreference) -> Self {
        let identities = members.iter().map(|member| json!(member)).collect();
        let definition = PoolDefinition {
            identities,
            preference,
        };
        self.pools.insert(name.to_owned(), definition);
        self
    }

    /// Records the week of each provider `identity` has used, as the door does.
    fn weeks(&self, identity: &str, weeks: &[(&str, &Week)]) {
        let seen = iso(NOW - HOUR);
        let providers: serde_json::Map<String, Value> = weeks
            .iter()
            .map(|(provider, week)| {
                let mut unified = json!({ "sevenDay": { "utilization": week.used, "resetsAt": iso(NOW + week.resets) } });
                if week.used >= 1.0 {
                    unified["sevenDay"]["status"] = json!("rejected");
                }
                if week.overage {
                    unified["overageStatus"] = json!("allowed");
                }
                let slice = json!({ "lastRequestAt": seen, "lastStatus": 200, "rateLimit": { "observedAt": seen, "headers": {}, "unified": unified } });
                ((*provider).to_owned(), slice)
            })
            .collect();
        let snapshot = json!({ "schemaVersion": 1, "identity": identity, "updatedAt": seen, "account": { "organizationRateLimitTier": "default_claude_max_20x" }, "providers": providers });
        let file = format!("{}/{identity}.json", self.paths.usage_snapshots_dir);
        self.write(file, &snapshot.to_string());
    }

    fn week(&self, identity: &str, week: &Week) {
        self.weeks(identity, &[("anthropic", week)]);
    }

    /// `work` spends its week tonight and `personal` has plenty but days away, so a pool picks `work`.
    fn work_soon(self) -> Self {
        self.week("work", &used(0.6, HOUR));
        self.week("personal", &used(0.1, 6.0 * DAY));
        self
    }

    fn prepare(&self, env: &[(&str, &str)], argv: &[&str]) -> Result<LaunchPlan, LaunchError> {
        let env = env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        self.prepare_in(env, argv)
    }

    fn prepare_in(
        &self,
        mut env: BTreeMap<String, String>,
        argv: &[&str],
    ) -> Result<LaunchPlan, LaunchError> {
        let home = self.base.join("home").to_string_lossy().into_owned();
        env.insert("HOME".to_owned(), home.clone());
        env.insert("AGENT_SHIM_HOME".to_owned(), self.paths.root.clone());
        let log = RecordingLogPort::new();
        *self.log.borrow_mut() = RecordingLogPort {
            info_lines: Arc::clone(&log.info_lines),
            report_rows: Arc::clone(&log.report_rows),
            report_lines: Arc::clone(&log.report_lines),
            warn_lines: Arc::clone(&log.warn_lines),
            error_lines: Arc::clone(&log.error_lines),
        };
        let farm_fs = RealFarmFs::new();
        let now = || self.clock.get();
        let sleep = |ms: f64| {
            self.slept.borrow_mut().push(ms);
            self.clock.set(self.clock.get() + ms);
        };
        let farm = FarmRuntime {
            fs: &farm_fs,
            claude_home: format!("{home}/.claude"),
            home: home.clone(),
            cwd: self.base.join("cwd").to_string_lossy().into_owned(),
            branch: None,
            branch_detached: None,
            classification_defaults: shipped_map(),
            classification_overlay: None,
            now_ms: &now,
            unique_suffix: "case".to_owned(),
            pid: std::process::id(),
            is_running: &|_| true,
            sleep_u64: &|_| {},
            sleep_f64: &sleep,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(2),
        };
        let credentials = RealCredentialPort::with_cache(self.paths.clone(), home);
        let stage = real_stage_control_plugin_hook(&self.paths);
        let argv: Vec<String> = argv.iter().map(|&arg| arg.to_owned()).collect();
        prepare_launch(&PrepareLaunchParams {
            paths: &self.paths,
            fs: &RealConfigFs,
            env: &env,
            argv: &argv,
            is_pid_alive: &|_| true,
            log: &log,
            resolve_claude_binary: &|_| {
                Ok(DiscoveredClaudeBinary {
                    path: "/usr/local/bin/claude".to_owned(),
                    source: VersionSource::Path,
                    version: self.version.map(str::to_owned),
                })
            },
            picked_identity: self.picked,
            directory_pinned_identity: None,
            directory_rule_config_profile: None,
            cli_flag_config_profile: None,
            global_default_config_profile: None,
            pools: Some(&self.pools),
            farm: Some(&farm),
            names_lock: None,
            frontdoor: Some(&self.door),
            headroom: None,
            credentials: Some(&credentials),
            probe_reachability: false,
            allow_missing_config_profile: false,
            update_mode: Some("off"),
            update_hook: None,
            supervised: self.supervised.as_ref(),
            hold: self
                .person
                .clone()
                .map(|person| person as Arc<dyn HoldPort + Send + Sync>),
            has_stored_login: Some(&|_| Ok(true)),
            has_usable_login: None,
            stage_control_plugin: Some(&stage),
            provider_targets: None,
            session_id_override: None,
        })
    }

    fn launch(&self, argv: &[&str]) -> LaunchPlan {
        self.prepare(&[], argv)
            .unwrap_or_else(|error| panic!("{argv:?}: {error}: {:?}", self.errors()))
    }

    /// The exit status and the lines of a launch that is refused.
    fn refused(&self, env: BTreeMap<String, String>, argv: &[&str]) -> (i32, String) {
        let error = self.prepare_in(env, argv).expect_err("a refusal");
        (
            error.exit_code(),
            format!("{}\n{error}", self.errors().join("\n")),
        )
    }

    /// The identity a launch of `argv` runs as.
    fn runs_as(&self, argv: &[&str]) -> String {
        let plan = self.launch(argv);
        let directory = plan.env["CLAUDE_CONFIG_DIR"].clone();
        let (parent, id) = directory.rsplit_once('/').expect("a directory");
        assert_eq!(parent, self.paths.identities_dir);
        id.to_owned()
    }

    fn errors(&self) -> Vec<String> {
        self.log.borrow().errors()
    }

    fn infos(&self) -> String {
        self.log.borrow().infos().join("\n")
    }

    fn warnings(&self) -> Vec<String> {
        self.log.borrow().warnings()
    }

    fn row(&self, label: &str) -> Option<ReportRow> {
        let log = self.log.borrow();
        let rows = log.report_rows.lock().expect("rows");
        rows.iter().find(|row| row.label == label).cloned()
    }

    fn launches(&self) -> Vec<String> {
        std::fs::read_dir(&self.paths.launches_dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.expect("an entry").path())
                    .map(|file| std::fs::read_to_string(file).expect("a record"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn iso(ms: f64) -> String {
    iso_of(ms).expect("an instant")
}

/// A share of a seven-day window used, and when the window resets.
struct Week {
    used: f64,
    resets: f64,
    /// Whether requests past the plan go on as extra usage.
    overage: bool,
}

fn used(used: f64, resets: f64) -> Week {
    Week {
        used,
        resets,
        overage: false,
    }
}

fn extra(resets: f64) -> Week {
    Week {
        used: 1.0,
        resets,
        overage: true,
    }
}

fn with(env: &BTreeMap<String, String>, changes: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut env = env.clone();
    for (name, value) in changes {
        env.insert((*name).to_owned(), (*value).to_owned());
    }
    env
}

fn headers(plan: &LaunchPlan) -> &str {
    plan.env
        .get("ANTHROPIC_CUSTOM_HEADERS")
        .map_or("", String::as_str)
}

mod started_from_another_session {
    use super::*;

    /// `work` takes its token from a command, as one in a password manager is read.
    fn world() -> World {
        let world = World::new();
        let token = json!({ "command": ["printf", "%s", TOKEN] });
        world.identity(
            "work",
            json!({ "credential": { "target": "oauthToken", "sources": [token] } }),
        );
        world.identity(
            "reader",
            json!({ "credential": { "target": "oauthToken", "sources": [{ "env": "CLAUDE_CODE_OAUTH_TOKEN" }] } }),
        );
        world.provider(
            "p",
            json!({ "ANTHROPIC_MODEL": "glm-4.6", "ANTHROPIC_CUSTOM_HEADERS": "x-provider-entry: 1" }),
        );
        world
    }

    fn inside(world: &World, env: &[(&str, &str)], argv: &[&str]) -> BTreeMap<String, String> {
        world.prepare(env, argv).expect("the parent").env.clone()
    }

    #[test]
    fn another_identity_starts_without_the_credential_its_parent_was_given() {
        let world = world();
        let parent = inside(&world, &[], &["@work", "--print"]);
        assert_eq!(parent["CLAUDE_CODE_OAUTH_TOKEN"], TOKEN);
        let child = world
            .prepare_in(parent.clone(), &["@personal", "--print"])
            .expect("a plan");
        assert!(!child.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));

        for (name, value) in [
            ("CLAUDE_CODE_OAUTH_TOKEN", "set-by-the-person"),
            ("ANTHROPIC_API_KEY", "set-by-the-person"),
        ] {
            let (code, said) = world.refused(with(&parent, &[(name, value)]), &["@personal"]);
            assert_eq!(code, 1, "{name}");
            let why = format!("{name} is set in the environment");
            assert!(said.contains(&why), "{said}");
        }
        // The value its credential would read is its parent's account.
        let (code, said) = world.refused(parent, &["@reader"]);
        assert_eq!(code, 64);
        assert!(said.contains("identity reader"), "{said}");
    }

    #[test]
    fn a_placeholder_its_parent_was_given_is_dropped_and_one_the_person_set_refused() {
        let world = world();
        let parent = inside(&world, &[], &["@work", "--provider", "p", "--print"]);
        assert_eq!(
            parent["ANTHROPIC_AUTH_TOKEN"],
            "agent-shim-provider-session"
        );
        let argv = ["@personal", "--no-provider", "--print"];
        let child = world.prepare_in(parent.clone(), &argv).expect("a plan");
        assert!(!child.env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        let changed = with(&parent, &[("ANTHROPIC_AUTH_TOKEN", "set-by-the-person")]);
        let (code, said) = world.refused(changed, &argv);
        assert_eq!(code, 1);
        assert!(said.contains("ANTHROPIC_AUTH_TOKEN is set in the environment"));
    }

    #[test]
    fn an_ambient_credential_is_refused_when_only_the_configuration_directory_is_inherited() {
        let env = with(
            &BTreeMap::new(),
            &[
                ("CLAUDE_CONFIG_DIR", "/somewhere/explicit"),
                ("ANTHROPIC_API_KEY", "set-by-the-person"),
            ],
        );
        let (code, said) = world().refused(env, &["@personal"]);
        assert_eq!(code, 1);
        assert!(said.contains("ANTHROPIC_API_KEY is set in the environment"));
    }

    #[test]
    fn a_bypass_list_a_provider_set_does_not_reach_a_child_without_it() {
        let world = world();
        world.provider("p", json!({ "NO_PROXY": "internal.example" }));
        let parent = inside(&world, &[], &["@work", "--provider", "p", "--print"]);
        assert!(parent["NO_PROXY"].contains("internal.example"));
        let argv = ["@personal", "--no-provider", "--no-track-usage", "--print"];
        let child = world.prepare_in(parent, &argv).expect("a plan");
        for name in ["NO_PROXY", "no_proxy"] {
            assert_eq!(child.env.get(name), None, "{name}");
        }
    }

    #[test]
    fn the_routing_of_a_provider_session_is_dropped_by_another_identity_and_kept_under_the_escape_hatch()
     {
        let world = world();
        let own = [("ANTHROPIC_CUSTOM_HEADERS", "x-user-header: keep")];
        let argv = ["@work", "--provider", "p", "--remote-control", "--print"];
        let parent = inside(&world, &own, &argv);
        assert_eq!(parent["AGENT_SHIM_PROVIDER"], "Example");
        assert_eq!(parent["ANTHROPIC_MODEL"], "glm-4.6");
        assert!(parent["ANTHROPIC_CUSTOM_HEADERS"].contains("x-agent-shim-provider: p"));

        let argv = ["@personal", "--no-provider", "--track-usage", "--print"];
        let child = world.prepare_in(parent.clone(), &argv).expect("a plan");
        assert_eq!(child.env.get("AGENT_SHIM_PROVIDER"), None);
        assert_eq!(child.env.get("ANTHROPIC_MODEL"), None);
        let sent = headers(&child);
        assert!(!sent.contains("x-agent-shim-provider") && !sent.contains("x-provider-entry"));
        assert!(sent.contains("x-agent-shim-identity: personal"), "{sent}");
        assert!(sent.contains("x-user-header: keep"), "{sent}");

        let argv = ["@personal", "--no-provider", "--no-track-usage", "--print"];
        let child = world.prepare_in(parent.clone(), &argv).expect("a plan");
        for name in [
            "HTTPS_PROXY",
            "NODE_EXTRA_CA_CERTS",
            "AGENT_SHIM_PROVIDER",
            "ANTHROPIC_MODEL",
            "AGENT_SHIM_INJECTED",
        ] {
            assert_eq!(child.env.get(name), None, "{name}");
        }
        assert_eq!(headers(&child), "x-user-header: keep");

        // A bare launch runs in its parent's own configuration directory, so it goes on as the parent's session.
        let child = world
            .prepare_in(parent.clone(), &["--print"])
            .expect("a plan");
        assert_eq!(child.env["CLAUDE_CONFIG_DIR"], parent["CLAUDE_CONFIG_DIR"]);
        assert_eq!(child.env["AGENT_SHIM_PROVIDER"], "Example");
        let sent = headers(&child);
        assert!(sent.contains("x-agent-shim-provider: p"), "{sent}");
        assert!(sent.contains("x-user-header: keep"), "{sent}");
        assert!(keeps_the_record(&parent, &child.env));
    }

    /// Whether every variable `parent`'s marker records is recorded the same in `child`'s.
    fn keeps_the_record(
        parent: &BTreeMap<String, String>,
        child: &BTreeMap<String, String>,
    ) -> bool {
        let marker = |env: &BTreeMap<String, String>| -> serde_json::Map<String, Value> {
            let marker: Value =
                serde_json::from_str(&env["AGENT_SHIM_INJECTED"]).expect("a marker");
            marker.as_object().expect("an object").clone()
        };
        let child = marker(child);
        marker(parent)
            .iter()
            .filter(|(name, _)| !name.contains([':', ',']))
            .all(|(name, digest)| child.get(name) == Some(digest))
    }

    #[test]
    fn the_credential_of_a_parent_session_is_kept_only_when_the_person_opts_in() {
        let world = world();
        let parent = inside(&world, &[], &["@work", "--print"]);
        assert_eq!(world.refused(parent.clone(), &["--print"]).0, 1);
        let opted = with(&parent, &[("AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL", "1")]);
        let child = world.prepare_in(opted, &["--print"]).expect("a plan");
        assert_eq!(child.env["CLAUDE_CODE_OAUTH_TOKEN"], TOKEN);
        assert!(keeps_the_record(&parent, &child.env));
    }
}

mod identity_credential {
    use super::*;

    /// `work` takes its token from a command that notes each run, and whether the names lock was held during it.
    fn world() -> World {
        let world = World::new();
        let noted = world.base.join("noted");
        let script = format!(
            "if test -e '{}/.identity-names.lock'; then echo locked; else echo free; fi >> '{}'; printf %s {TOKEN}",
            world.paths.root,
            noted.display()
        );
        world.identity(
            "work",
            json!({ "credential": { "target": "oauthToken", "sources": [{ "command": ["sh", "-c", script] }] } }),
        );
        world
    }

    fn noted(world: &World) -> String {
        std::fs::read_to_string(world.base.join("noted")).unwrap_or_default()
    }

    #[test]
    fn is_read_with_the_names_lock_held_and_reaches_the_childs_environment_alone() {
        let world = world();
        let plan = world.launch(&["@work", "--print"]);
        assert_eq!(noted(&world), "locked\n");
        assert_eq!(plan.env["CLAUDE_CODE_OAUTH_TOKEN"], TOKEN);
        assert!(!plan.args.join(" ").contains(TOKEN));
        let log = world.log.borrow();
        let said = [log.infos(), log.warnings(), log.errors(), log.reports()].concat();
        assert!(!said.join("\n").contains(TOKEN));
        drop(log);
        let row = world.row("credential").expect("a row");
        assert_eq!(row.detail.as_deref(), Some("the identity's own"));
        assert!(row.value.starts_with("oauthToken from "), "{row:?}");
        let lock = format!("{}/.identity-names.lock", world.paths.root);
        assert!(!Path::new(&lock).exists());
    }

    #[test]
    fn is_not_read_when_a_provider_or_an_inherited_directory_takes_its_place() {
        let world = world();
        let plan = world.launch(&["@work", "--provider", "p", "--print"]);
        assert_eq!(plan.env.get("CLAUDE_CODE_OAUTH_TOKEN"), None);
        assert_eq!(
            plan.env["ANTHROPIC_AUTH_TOKEN"],
            "agent-shim-provider-session"
        );
        let inherited = ("CLAUDE_CONFIG_DIR", "/somewhere/explicit");
        let plan = world
            .prepare(&[inherited, ("AGENT_SHIM_IDENTITY", "work")], &["--print"])
            .expect("a plan");
        assert_eq!(plan.env.get("CLAUDE_CODE_OAUTH_TOKEN"), None);
        assert_eq!(noted(&world), "");

        // An identity named on the command line owns its directory, whatever was inherited.
        let plan = world
            .prepare(&[inherited], &["@work", "--print"])
            .expect("a plan");
        assert_eq!(plan.env["CLAUDE_CODE_OAUTH_TOKEN"], TOKEN);
    }
}

mod hold {
    use super::*;

    fn held(
        world: &mut World,
        env: &[(&str, &str)],
        argv: &[&str],
    ) -> (HoldOutcome, Vec<u64>, usize) {
        let someone = world
            .person
            .get_or_insert_with(|| person(true, HoldKey::Key))
            .clone();
        someone.slept.lock().expect("slept").clear();
        someone.asked.store(0, Ordering::Relaxed);
        let argv = [&["@work"], argv].concat();
        let plan = world.prepare(env, &argv).expect("a plan");
        let (_, outcome) = plan.hold();
        let slept = someone.slept.lock().expect("slept").clone();
        (outcome, slept, someone.asked.load(Ordering::Relaxed))
    }

    fn setting(world: &World, launch: Value) {
        let global = json!({ "launch": launch }).to_string();
        world.write(&world.paths.global_config_file, &global);
    }

    #[test]
    fn a_launch_waits_for_a_key_or_a_time_when_it_is_asked_to() {
        let mut world = World::new();
        let go = HoldOutcome::Go;
        assert_eq!(held(&mut world, &[], &["--print"]), (go, vec![], 0));
        assert_eq!(
            held(&mut world, &[], &["--pause", "--print"]),
            (go, vec![], 1)
        );
        assert_eq!(
            held(&mut world, &[], &["--delay", "3s"]),
            (go, vec![3000], 0)
        );

        setting(&world, json!({ "pause": true }));
        assert_eq!(held(&mut world, &[], &[]), (go, vec![], 1));
        let off = [("AGENT_SHIM_PAUSE", "0")];
        assert_eq!(held(&mut world, &off, &[]), (go, vec![], 0));
        setting(&world, json!({ "pause": false }));
        assert_eq!(held(&mut world, &off, &["--pause"]), (go, vec![], 1));
        setting(&world, json!({ "delay": "2s" }));
        assert_eq!(held(&mut world, &[], &[]), (go, vec![2000], 0));
    }

    #[test]
    fn an_interrupted_pause_cancels_and_nobody_watching_is_not_waited_for() {
        let mut world = World::new();
        world.person = Some(person(true, HoldKey::Interrupt));
        assert_eq!(
            held(&mut world, &[], &["--pause"]).0,
            HoldOutcome::Cancelled
        );
        world.person = Some(person(false, HoldKey::Key));
        let asked = ["--pause", "--delay", "3s"];
        assert_eq!(held(&mut world, &[], &asked), (HoldOutcome::Go, vec![], 0));
    }

    #[test]
    fn the_flags_of_a_hold_are_not_claudes() {
        let mut world = World::new();
        world.version = None;
        let plan = world.launch(&["@work", "--pause", "--delay", "3s", "--print"]);
        assert_eq!(plan.args, ["--print"]);
    }
}

mod record {
    use super::*;

    #[test]
    fn a_launch_is_recorded_until_it_is_released() {
        let world = World::new();
        let plan = world.launch(&["@work", "--print"]);
        let records = world.launches();
        assert_eq!(records.len(), 1);
        let record: Value = serde_json::from_str(&records[0]).expect("a record");
        assert_eq!(record["identity"], "work");
        assert_eq!(record["pid"], std::process::id());
        plan.release();
        assert!(world.launches().is_empty());
        plan.release();
    }

    #[test]
    fn a_launch_that_fails_after_it_was_recorded_leaves_no_record() {
        let mut world = World::new();
        world.door.down = true;
        let (_, said) = world.refused(BTreeMap::new(), &["@work", "--print"]);
        assert!(said.contains("the front door is down"), "{said}");
        assert!(world.launches().is_empty());
        // The record had been made, and its directory with it.
        assert!(Path::new(&world.paths.launches_dir).exists());
    }

    #[test]
    fn a_launch_that_builds_no_farm_is_not_recorded() {
        let world = World::new();
        let elsewhere = [("CLAUDE_CONFIG_DIR", "/somewhere/else")];
        let _plan = world.prepare(&elsewhere, &["--print"]).expect("a plan");
        assert!(!Path::new(&world.paths.launches_dir).exists());
    }
}

mod pool {
    use super::*;

    const MAIN: [&str; 2] = ["@pool:main", "--print"];

    #[test]
    fn the_member_whose_week_ends_first_is_picked_and_the_reason_said() {
        let world = World::new().work_soon();
        let plan = world.launch(&MAIN);
        assert_eq!(plan.decision.identity.as_deref(), Some("work"));
        assert_eq!(plan.decision.identity_source, "argv");
        let pool = plan.decision.pool.as_ref().expect("a pool");
        assert_eq!(pool.name, "main");
        assert!(pool.reasons.join("\n").contains("7d 60% used"), "{pool:?}");
        assert!(pool.moved_off.is_none() && pool.provider.is_none());
        let row = world.row("pool").expect("a row");
        assert_eq!(row.value, "main");
        assert!(row.detail.expect("a detail").contains("7d 60% used"));
        assert!(row.notes.is_empty());
        let account = world.row("account").expect("a row");
        assert_eq!((account.value.as_str(), account.detail), ("20x", None));
        let quota = world.row("quota").expect("a row");
        assert_eq!(quota.value, "7d 60% used, resets in 1h");
        assert_eq!(quota.detail.as_deref(), Some("recorded 1h ago"));
        assert_eq!(world.door.asked.load(Ordering::Relaxed), 1);
        world.launch(&["@pool:main", "--no-track-usage", "--print"]);
        assert_eq!(world.door.asked.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn every_member_is_listed_when_the_launch_asks_why() {
        let world = World::new().work_soon();
        world.launch(&["@pool:main", "--explain", "--print"]);
        let notes = world.row("pool").expect("a row").notes;
        let ranked: Vec<&String> = notes
            .iter()
            .filter(|line| line.starts_with(|first: char| first.is_ascii_digit()))
            .collect();
        assert_eq!(ranked.len(), 2, "{notes:?}");
        assert!(ranked[0].contains("work [scored") && ranked[0].contains("(picked)"));
        assert!(ranked[1].contains("personal [scored") && !ranked[1].contains("(picked)"));
        assert!(notes[1].contains("7d 60% used"), "{notes:?}");
    }

    #[test]
    fn an_identity_picked_by_hand_takes_the_pools_place() {
        let mut world = World::new().work_soon();
        world.picked = Some("personal");
        let plan = world.launch(&MAIN);
        assert_eq!(plan.decision.identity.as_deref(), Some("personal"));
        assert!(plan.decision.pool.is_none());
        world.picked = None;
        assert!(world.launch(&["@work", "--print"]).decision.pool.is_none());
    }

    #[test]
    fn listed_order_and_a_nested_pool_are_followed() {
        let listed = RankPreference::Listed;
        let world = World::new()
            .pool("listed", &["personal", "work"], listed)
            .pool("outer", &["personal", "pool:fleet"], listed)
            .pool("fleet", &["work"], RankPreference::Score)
            .work_soon();
        assert_eq!(world.runs_as(&["@pool:listed", "--print"]), "personal");
        world.week("personal", &used(1.0, 2.0 * HOUR));
        assert_eq!(world.runs_as(&["@pool:outer", "--print"]), "work");
        let row = world.row("pool").expect("a row");
        assert_eq!(row.value, "outer");
        let why = row.detail.expect("a detail");
        assert!(why.contains("picked by pool \"fleet\""), "{why}");
    }

    #[test]
    fn a_pool_the_environment_names_gives_way_to_an_inherited_directory_and_one_typed_does_not() {
        let world = World::new().work_soon();
        let elsewhere = ("CLAUDE_CONFIG_DIR", "/elsewhere");
        let named = ("AGENT_SHIM_IDENTITY", "pool:main");
        let plan = world
            .prepare(&[elsewhere, named], &["--print"])
            .expect("a plan");
        assert_eq!(plan.env["CLAUDE_CONFIG_DIR"], "/elsewhere");
        assert!(world.row("pool").is_none());
        let plan = world.prepare(&[elsewhere], &MAIN).expect("a plan");
        assert!(plan.env["CLAUDE_CONFIG_DIR"].ends_with("/identities/work"));
        assert!(world.warnings().join("\n").contains("/elsewhere"));
    }

    /// Launches of a pool that waits, which the clock moves on for, and of the same pool that does not.
    #[test]
    fn a_launch_that_may_wait_sleeps_until_a_member_returns() {
        let wait = ["@pool:main", "--wait", "--print"];
        let world = World::new();
        world.week("work", &used(1.0, 2.0 * HOUR));
        world.week("personal", &used(1.0, HOUR));
        let (code, said) = world.refused(BTreeMap::new(), &MAIN);
        assert_eq!(code, 1);
        assert!(
            said.contains("personal, returns at") && said.contains("--wait"),
            "{said}"
        );
        assert_eq!(world.runs_as(&wait), "personal");
        assert_eq!(*world.slept.borrow(), [HOUR]);
        assert!(world.infos().contains("waiting until"));
    }

    #[test]
    fn a_member_on_extra_usage_is_launched_at_once_unless_the_launch_may_wait() {
        let world = World::new();
        world.week("work", &extra(2.0 * HOUR));
        world.week("personal", &extra(HOUR));
        assert_eq!(world.runs_as(&MAIN), "personal");
        let why = world.row("pool").expect("a row").detail.expect("a detail");
        assert!(why.contains("plan exhausted until"), "{why}");
        assert!(world.slept.borrow().is_empty());

        let world = World::new();
        world.week("work", &extra(2.0 * HOUR));
        world.week("personal", &extra(HOUR));
        assert_eq!(
            world.runs_as(&["@pool:main", "--wait", "--print"]),
            "personal"
        );
        assert_eq!(*world.slept.borrow(), [HOUR]);
        let said = world.infos();
        assert!(said.contains("on extra usage; waiting until"), "{said}");
        let why = world.row("pool").expect("a row").detail.expect("a detail");
        assert!(!why.contains("plan exhausted until"), "{why}");
    }

    #[test]
    fn a_pick_that_would_run_dry_is_waited_out_for_a_member_that_returns_first() {
        let world = World::new();
        let reset = NOW + 4.0 * HOUR;
        let record = |ago: f64, share: f64| json!({ "schemaVersion": 1, "at": iso(NOW - ago), "identity": "work", "provider": "anthropic", "route": "anthropic", "method": "POST", "endpoint": "/v1/messages", "status": 200, "latencyMs": 1, "durationMs": 1, "outcome": "completed", "rateLimitHeaders": { "anthropic-ratelimit-unified-5h-utilization": share.to_string(), "anthropic-ratelimit-unified-5h-reset": format!("{}", (reset / 1000.0).floor()) } });
        let day = &iso(NOW)[..10];
        let log = format!("{}/{day}.1.jsonl", world.paths.usage_log_dir);
        let lines = format!("{}\n{}\n", record(30.0 * MINUTE, 0.5), record(0.0, 0.8));
        world.write(log, &lines);
        let seen = iso(NOW - HOUR);
        let hot = json!({ "schemaVersion": 1, "identity": "work", "updatedAt": seen, "account": { "organizationRateLimitTier": "default_claude_max_20x" }, "providers": { "anthropic": { "lastRequestAt": seen, "lastStatus": 200, "rateLimit": { "observedAt": seen, "headers": {}, "unified": { "fiveHour": { "utilization": 0.8, "resetsAt": iso(reset) }, "sevenDay": { "utilization": 0.1, "resetsAt": iso(NOW + 6.0 * DAY) } } } } } });
        let file = format!("{}/work.json", world.paths.usage_snapshots_dir);
        world.write(file, &hot.to_string());
        world.week("personal", &used(1.0, 10.0 * MINUTE));

        assert_eq!(world.runs_as(&MAIN), "work");
        assert_eq!(
            world.runs_as(&["@pool:main", "--wait", "--print"]),
            "personal"
        );
        assert_eq!(*world.slept.borrow(), [10.0 * MINUTE]);
        let said = world.infos();
        let why = "would run dry before its window resets; waiting until";
        assert!(said.contains(why), "{said}");
    }

    /// A launch as `work`, after which `personal` becomes the better pick and `later` passes.
    fn after(later: f64) -> World {
        let world = World::new().work_soon();
        assert_eq!(world.runs_as(&MAIN), "work");
        assert!(world.row("moved").is_none());
        world.week("work", &used(0.6, 6.0 * DAY));
        world.week("personal", &used(0.1, HOUR));
        world.clock.set(NOW + later);
        world
    }

    #[test]
    fn the_last_pick_is_kept_while_its_prompt_cache_is_warm() {
        let world = after(5.0 * MINUTE);
        assert_eq!(world.runs_as(&MAIN), "work");
        let why = world.row("pool").expect("a row").detail.expect("a detail");
        assert!(why.contains("prompt cache still warm"), "{why}");
        assert!(world.row("moved").is_none());

        let world = after(65.0 * MINUTE);
        assert_eq!(world.runs_as(&MAIN), "personal");
        let moved = world.row("moved").expect("a row");
        assert_eq!(moved.value, "work -> personal");
        let why = "this directory last ran as work 1h ago";
        assert_eq!(moved.detail.as_deref(), Some(why));
        assert!(moved.notice);
    }

    #[test]
    fn a_resumed_conversation_keeps_its_member_until_its_plan_is_spent() {
        let resume = ["@pool:main", "--resume"];
        let world = after(65.0 * MINUTE);
        assert_eq!(world.runs_as(&resume), "work");
        let why = world.row("pool").expect("a row").detail.expect("a detail");
        assert!(why.contains("resuming a conversation"), "{why}");
        // After the terminator the flag is an argument of a subcommand.
        let world = after(65.0 * MINUTE);
        let argv = ["@pool:main", "--", "mcp", "--resume"];
        assert_eq!(world.runs_as(&argv), "personal");

        let world = after(65.0 * MINUTE);
        world.week("work", &extra(6.0 * DAY));
        let plan = world.launch(&resume);
        assert_eq!(plan.decision.identity.as_deref(), Some("personal"));
        let pool = plan.decision.pool.as_ref().expect("a pool");
        let left = pool.moved_off.as_ref().expect("a member left");
        assert_eq!(left.identity, "work");
        assert!(left.reason.contains("continues as extra usage"), "{left:?}");
        let moved = world.row("moved").expect("a row");
        assert_eq!(moved.value, "work -> personal");
        assert!(moved.notice);
        let why = moved.detail.expect("a detail");
        assert!(
            why.contains("the resumed conversation could not stay: "),
            "{why}"
        );
        let pick = world.row("pool").expect("a row").detail.expect("a detail");
        assert!(!pick.contains("moved off"), "{pick}");
    }
}

mod pool_for_a_provider {
    use super::*;

    const ON_P: [&str; 4] = ["@pool:main", "--provider", "p", "--print"];
    const PLAIN: [&str; 2] = ["@pool:main", "--print"];

    fn spent() -> Week {
        used(1.0, 2.0 * DAY)
    }

    fn open() -> Week {
        used(0.2, 6.0 * DAY)
    }

    /// Both members have spent their Claude week, and the provider's is open for both.
    fn world() -> World {
        let world = World::new();
        for identity in ["work", "personal"] {
            world.weeks(identity, &[("anthropic", &spent()), ("p", &open())]);
        }
        world
    }

    fn all_refused(world: &World, argv: &[&str]) {
        let (code, said) = world.refused(BTreeMap::new(), argv);
        assert_eq!(code, 1);
        let why = "every member of pool \"main\" is refused right now";
        assert!(said.contains(why), "{said}");
    }

    #[test]
    fn members_are_ranked_on_the_provider_the_launch_uses() {
        let world = world();
        let plan = world.launch(&["@pool:main", "--provider", "p", "--explain", "--print"]);
        let pool = plan.decision.pool.as_ref().expect("a pool");
        assert_eq!(pool.provider.as_deref(), Some("p"));
        assert_eq!(plan.decision.provider.as_deref(), Some("p"));
        let row = world.row("pool").expect("a row");
        let why = row.detail.expect("a detail");
        assert!(why.contains("ranked on provider p"), "{why}");
        let ranked = row
            .notes
            .iter()
            .filter(|line| line.starts_with(|first: char| first.is_ascii_digit()));
        assert!(ranked.clone().count() == 2 && ranked.clone().all(|l| l.contains("on provider p")));
        drop(plan);
        all_refused(&world, &PLAIN);

        world.weeks("work", &[("anthropic", &open()), ("p", &spent())]);
        assert_eq!(world.runs_as(&ON_P), "personal");
        world.weeks("personal", &[("anthropic", &open()), ("p", &spent())]);
        all_refused(&world, &ON_P);
        // No reading for the provider is unknown, which is not refused.
        world.week("work", &spent());
        world.week("personal", &spent());
        world.launch(&ON_P);
    }

    #[test]
    fn members_are_ranked_on_the_provider_each_declares() {
        let world = world();
        world.identity("work", json!({ "provider": "p" }));
        assert_eq!(world.runs_as(&PLAIN), "work");
        world.identity("personal", json!({ "provider": "p" }));
        world.launch(&PLAIN);
        all_refused(&world, &["@pool:main", "--no-provider", "--print"]);
    }

    #[test]
    fn members_are_ranked_on_the_provider_the_configuration_pins() {
        let world = world();
        let global = json!({ "launch": { "provider": "p" } }).to_string();
        world.write(&world.paths.global_config_file, &global);
        world.launch(&PLAIN);
    }

    #[test]
    fn listed_order_and_a_warm_cache_are_followed_on_the_providers_own_week() {
        let world = world().pool("listed", &["work", "personal"], RankPreference::Listed);
        world.weeks("work", &[("anthropic", &open()), ("p", &spent())]);
        let argv = ["@pool:listed", "--provider", "p", "--print"];
        assert_eq!(world.runs_as(&argv), "personal");

        let world = self::world();
        let soon = used(0.1, HOUR);
        world.weeks("work", &[("anthropic", &spent()), ("p", &soon)]);
        assert_eq!(world.runs_as(&ON_P), "work");
        world.weeks("work", &[("anthropic", &spent()), ("p", &open())]);
        world.weeks("personal", &[("anthropic", &spent()), ("p", &soon)]);
        assert_eq!(world.runs_as(&ON_P), "work");
    }
}

mod supervised {
    use super::*;

    fn run(
        conversation: ClaudeConversation,
        member: Option<&str>,
        from: Option<&str>,
    ) -> SupervisedLaunch {
        SupervisedLaunch {
            session_id: SESSION.to_owned(),
            conversation_id: None,
            conversation: Some(conversation),
            member: member.map(str::to_owned),
            from: from.map(str::to_owned),
            model: None,
            settings: None,
            settings_file: None,
        }
    }

    #[test]
    fn a_session_starts_and_resumes_under_the_id_its_supervisor_gave_it() {
        let mut world = World::new().work_soon();
        let plan = world.launch(&["@pool:main", "--model", "opus"]);
        assert_eq!(plan.session_id.len(), 36);
        assert!(!plan.args.contains(&"--session-id".to_owned()));
        drop(plan);

        world.supervised = Some(run(ClaudeConversation::Start, None, None));
        let plan = world.launch(&["@pool:main", "--model", "opus"]);
        assert_eq!(plan.session_id, SESSION);
        let last = format!("--session-id {SESSION}");
        assert!(plan.args.join(" ").ends_with(&last), "{:?}", plan.args);
        drop(plan);

        world.supervised = Some(run(ClaudeConversation::AsGiven, None, None));
        let plan = world.launch(&["@pool:main", "--resume", SESSION]);
        let named = plan.args.iter().filter(|arg| *arg == "--resume").count();
        assert_eq!(named, 1, "{:?}", plan.args);
        assert!(!plan.args.contains(&"--session-id".to_owned()));
    }

    #[test]
    fn a_relaunch_runs_as_the_member_it_was_given_and_says_where_it_came_from() {
        let mut world = World::new().work_soon();
        let moved = run(ClaudeConversation::Resume, Some("personal"), Some("work"));
        world.supervised = Some(moved);
        let plan = world
            .prepare(
                &[("CLAUDE_CONFIG_DIR", "/inherited")],
                &["@pool:main", "--continue", "--model", "opus"],
            )
            .expect("a plan");
        assert!(plan.env["CLAUDE_CONFIG_DIR"].ends_with("/identities/personal"));
        let last = format!("--model opus --resume {SESSION}");
        assert!(plan.args.join(" ").ends_with(&last), "{:?}", plan.args);
        assert!(!plan.args.contains(&"--continue".to_owned()));
        let pool = plan.decision.pool.as_ref().expect("a pool");
        assert_eq!(
            pool.reasons,
            ["resumed here by the supervising launcher after the previous member ran out of quota"]
        );
        let row = world.row("moved").expect("a row");
        assert_eq!(row.value, "work -> personal");
        let why = "work ran out of quota; the session resumed here";
        assert_eq!(row.detail.as_deref(), Some(why));
        assert!(row.notice);
        // The inherited directory was spoken of at the session's first launch.
        assert_eq!(world.warnings(), [""; 0]);
    }
}

mod control_plugin {
    use super::*;

    fn loaded(plan: &LaunchPlan) -> Option<PathBuf> {
        let at = plan.args.iter().position(|arg| arg == "--plugin-dir")?;
        Some(PathBuf::from(&plan.args[at + 1]))
    }

    #[test]
    fn a_session_loads_it_and_its_release_removes_it() {
        let world = World::new();
        for argv in [&["@work", "--print", "hello"][..], &["@work"]] {
            let plan = world.launch(argv);
            let directory = loaded(&plan).expect("the plugin");
            assert!(directory.is_dir());
            assert!(
                !world
                    .warnings()
                    .join("\n")
                    .contains("has not been verified")
            );
            plan.release();
            assert!(!directory.exists());
        }
    }

    #[test]
    fn a_bare_session_a_subcommand_and_an_unknown_version_go_without_it() {
        let mut world = World::new();
        let bare = ["@work", "--bare", "--print", "hello"];
        assert!(loaded(&world.launch(&bare)).is_none());
        let flags = [("CLAUDE_EXTRA_FLAGS", "--bare")];
        let plan = world
            .prepare(&flags, &["@work", "--print", "hello"])
            .expect("a plan");
        assert!(plan.args.contains(&"--bare".to_owned()) && loaded(&plan).is_none());
        let plan = world.launch(&["@work", "plugin", "list"]);
        assert_eq!(plan.args, ["plugin", "list"]);
        drop(plan);
        for version in [None, Some("9.9.9")] {
            world.version = version;
            assert!(loaded(&world.launch(&["@work", "--print", "hello"])).is_none());
        }
    }

    #[test]
    fn a_session_it_cannot_be_recorded_for_starts_without_it_and_says_so() {
        let world = World::new();
        world.write(&world.paths.launch_control_dir, "a file in its place");
        let plan = world.launch(&["@work", "--print", "hello"]);
        assert!(loaded(&plan).is_none());
        let said = world.warnings().join("\n");
        let why = "could not be staged, so this session starts without it";
        assert!(said.contains(why), "{said}");
    }
}
