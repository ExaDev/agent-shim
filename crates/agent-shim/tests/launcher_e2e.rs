//! End-to-end integration tests for Claude/Codex launch orchestration, farm disk I/O,
//! locks, prompt wizards/picker, pool ranking/refresh, and rollback guarantees.
//!
//! Every test allocates an isolated directory under `std::env::temp_dir()` and cleans it up
//! on drop, never touching real `$HOME`, `~/.claude`, `~/.codex`, or `~/.agent-shim`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_shim::launcher::claude::{
    FarmRuntime, FrontDoorLaunchPort, HeadroomLaunchPort, HeadroomLaunchUp, PrepareLaunchParams,
    ReleaseFn, SpawnChildPort, prepare_launch, resolve_launch, run_launch_plan, run_native_launch,
};
use agent_shim::launcher::codex::{
    CodexLaunchOptions, check_codex_config_args, parse_codex_argv, prepare_codex_launch,
};
use agent_shim::launcher::picker::{PickerOutcome, RunIdentityPickerParams, run_identity_picker};
use agent_shim::launcher::pool::refresh_stale_pool_members;
use agent_shim::launcher::real_ports::{
    AGENT_SHIM_LAUNCHER_PID, IdentityNamesLockPorts, RealConfigFs, RealCredentialPort, RealFarmFs,
    acquire_identity_names_lock, mark_launched_child, refuse_launch_loop, with_identity_names_lock,
};
use agent_shim::launcher::wizards::{
    KeychainLoginCheck, ProfileWizardMode, SHIPPED_CATEGORY_DEFAULTS, run_identity_wizard,
    run_profile_wizard,
};
use agent_shim::launcher::{LaunchError, RecordingLogPort};
use agent_shim_core::classify::shipped_map;
#[cfg(unix)]
use agent_shim_core::config_store::{ConfigFs, FsEntryKind};
use agent_shim_core::credentials::CREDENTIAL_UNAVAILABLE_EXIT;
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::argv::parse_launcher_argv;
use agent_shim_core::launcher_core::farm::{
    ClassificationPair, FarmFs, FarmLockOptions, FarmNodeKind, RecoverFarmParams, ResyncFarmParams,
    recover_farm_warning, resync_farm,
};
use agent_shim_core::launcher_core::flags::{HoldKey, HoldPort, LAUNCH_CANCELLED_EXIT};
use agent_shim_core::launcher_core::identity::decide_identity;
use agent_shim_core::launcher_core::identity::{DecideIdentityParams, load_cascade_sources};
use agent_shim_core::launcher_core::lock::IdentityLockError;
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::walk::assemble_cascade;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_core::stores::identities::{add_identity, identity_id_of, read_identity};
use agent_shim_core::stores::models::write_models;
use agent_shim_core::stores::pools::{PoolPolicy, add_pool};
use agent_shim_core::stores::profiles::read_profile;
use agent_shim_core::stores::providers::{add_provider, write_provider_aliases};
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::pool_pick::{
    PoolDefinition, ProviderResolution, load_pool_members, record_sticky_pick,
};
use agent_shim_core::usage::rate_limit::{QuotaWindow, UnifiedRateLimit};
use agent_shim_core::usage::store::{
    UsageStore, read_account_metadata_strict, read_usage_snapshot,
};
use agent_shim_core::usage::windows::RateLimitState;
use agent_shim_core::version_discovery::{DiscoveredClaudeBinary, VersionSource};
use agent_shim_door::keepers::{
    AnthropicRecordFn, AnthropicUsageProbeFn, AnthropicUsageRefresher, AnthropicUsageRefresherDeps,
};
use agent_shim_door::real_port::RealEnsuredFrontDoor;
use agent_shim_door::state::FrontDoorSessionDetails;
use agent_shim_host::tty_prompts::{
    ConfirmParams, MultiselectParams, PromptOutcome, PromptsPort, ScriptedAnswer, ScriptedPrompts,
    SelectParams, TextParams,
};
use agent_shim_host::{is_time_zone, parse_url};
use serde_json::{Map, Value, json};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempRoot {
    base: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
    claude_home: PathBuf,
    codex_home: PathBuf,
    paths: LayoutPaths,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "as-launcher-e2e-{tag}-{}-{id}-{nanos}",
            std::process::id()
        ));
        let home = base.join("home");
        let cwd = base.join("cwd");
        let claude_home = home.join(".claude");
        let codex_home = home.join(".codex");
        let root = base.join("agent-shim-state");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&cwd).expect("create cwd");
        std::fs::create_dir_all(&claude_home).expect("create claude_home");
        std::fs::create_dir_all(&codex_home).expect("create codex_home");
        std::fs::create_dir_all(&root).expect("create state root");
        let paths = LayoutPaths::build(&root.to_string_lossy());
        Self {
            base,
            home,
            cwd,
            claude_home,
            codex_home,
            paths,
        }
    }

    fn base_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), self.home.to_string_lossy().into_owned());
        env.insert("AGENT_SHIM_HOME".to_owned(), self.paths.root.clone());
        env.insert(
            "AGENT_SHIM_CLAUDE_HOME".to_owned(),
            self.claude_home.to_string_lossy().into_owned(),
        );
        env.insert(
            "CODEX_HOME".to_owned(),
            self.codex_home.to_string_lossy().into_owned(),
        );
        env.insert("AGENT_SHIM_QUIET_HOLD".to_owned(), "1".to_owned());
        env
    }

    fn make_fake_binary(&self, name: &str) -> String {
        let bin_dir = self.base.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("create bin dir");
        let bin = bin_dir.join(name);
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").expect("write binary");
        #[cfg(unix)]
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod binary");
        bin.to_string_lossy().into_owned()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn fixed_now(ms: f64) -> impl Fn() -> f64 {
    move || ms
}

fn never_running(_pid: u32) -> bool {
    false
}

fn no_sleep(_ms: u64) {}
fn no_sleep_f64(_ms: f64) {}

struct FakeFrontDoor {
    ensured: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
    fail_with: Option<String>,
    bundle_path: String,
}

impl FakeFrontDoor {
    fn new(bundle_path: String) -> Self {
        Self {
            ensured: Arc::new(AtomicUsize::new(0)),
            released: Arc::new(AtomicUsize::new(0)),
            fail_with: None,
            bundle_path,
        }
    }
}

impl FrontDoorLaunchPort for FakeFrontDoor {
    fn ensure(
        &self,
        _paths: &LayoutPaths,
        _inherited_extra_ca_certs: Option<&str>,
        _session: Option<FrontDoorSessionDetails>,
    ) -> Result<(RealEnsuredFrontDoor, ReleaseFn), String> {
        if let Some(ref err) = self.fail_with {
            return Err(err.clone());
        }
        self.ensured.fetch_add(1, Ordering::SeqCst);
        let rel_count = Arc::clone(&self.released);
        let release: ReleaseFn = Box::new(move || {
            rel_count.fetch_add(1, Ordering::SeqCst);
        });
        Ok((
            RealEnsuredFrontDoor {
                port: 43123,
                connect_port: 43124,
                supervisor_pid: 4242,
                trust_bundle_path: self.bundle_path.clone(),
                trust_warning: None,
                session_token: "test-fd-token".to_owned(),
            },
            release,
        ))
    }

    fn wait_for_catalogues(
        &self,
        _paths: &LayoutPaths,
        _supervisor_pid: u32,
        _env: &BTreeMap<String, String>,
        _home: &str,
    ) -> Option<String> {
        None
    }
}

struct FakeHeadroom {
    ensured: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
    fail_with: Option<String>,
    socket_path: String,
}

impl FakeHeadroom {
    fn new(socket_path: String) -> Self {
        Self {
            ensured: Arc::new(AtomicUsize::new(0)),
            released: Arc::new(AtomicUsize::new(0)),
            fail_with: None,
            socket_path,
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            ensured: Arc::new(AtomicUsize::new(0)),
            released: Arc::new(AtomicUsize::new(0)),
            fail_with: Some(msg.to_owned()),
            socket_path: String::new(),
        }
    }
}

impl HeadroomLaunchPort for FakeHeadroom {
    fn ensure(
        &self,
        _paths: &LayoutPaths,
        cwd: &str,
        _routes_provider: bool,
    ) -> Result<(HeadroomLaunchUp, ReleaseFn), String> {
        if let Some(ref err) = self.fail_with {
            return Err(err.clone());
        }
        self.ensured.fetch_add(1, Ordering::SeqCst);
        let rel_count = Arc::clone(&self.released);
        let release: ReleaseFn = Box::new(move || {
            rel_count.fetch_add(1, Ordering::SeqCst);
        });
        Ok((
            HeadroomLaunchUp {
                socket_path: self.socket_path.clone(),
                project_id: cwd.to_owned(),
            },
            release,
        ))
    }
}

#[derive(Clone, Debug)]
struct SpawnCall {
    bin: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

struct FakeSpawn {
    calls: Mutex<Vec<SpawnCall>>,
    exit_code: i32,
}

impl FakeSpawn {
    fn new(exit_code: i32) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            exit_code,
        }
    }

    fn recorded(&self) -> Vec<SpawnCall> {
        self.calls.lock().expect("spawn lock").clone()
    }
}

impl SpawnChildPort for FakeSpawn {
    fn spawn_inherit(
        &self,
        bin: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<i32, LaunchError> {
        self.calls.lock().expect("spawn lock").push(SpawnCall {
            bin: bin.to_owned(),
            args: args.to_vec(),
            env: env.clone(),
        });
        Ok(self.exit_code)
    }
}

struct FakeHold {
    attended: bool,
    key: HoldKey,
    slept: Mutex<Vec<u64>>,
    waited: AtomicUsize,
}

impl FakeHold {
    fn interrupting() -> Arc<Self> {
        Arc::new(Self {
            attended: true,
            key: HoldKey::Interrupt,
            slept: Mutex::new(Vec::new()),
            waited: AtomicUsize::new(0),
        })
    }

    fn continuing() -> Arc<Self> {
        Arc::new(Self {
            attended: true,
            key: HoldKey::Key,
            slept: Mutex::new(Vec::new()),
            waited: AtomicUsize::new(0),
        })
    }
}

impl HoldPort for FakeHold {
    fn attended(&self) -> bool {
        self.attended
    }

    fn sleep(&self, ms: u64) {
        self.slept.lock().expect("sleep lock").push(ms);
    }

    fn wait_for_key(&self) -> HoldKey {
        self.waited.fetch_add(1, Ordering::SeqCst);
        self.key
    }
}

struct FakeKeychainCheck;

impl KeychainLoginCheck for FakeKeychainCheck {
    fn require_no_leftover_login(
        &self,
        _identity_dir: &str,
        _name: &str,
    ) -> Result<(), LaunchError> {
        Ok(())
    }

    fn cached_credential_exists(&self, _owner: &str) -> Result<bool, LaunchError> {
        Ok(false)
    }
}

fn dir_entries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|x| x.file_name().to_string_lossy().into_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn seeded_work_identity(root: &TempRoot) -> String {
    let cfg_fs = RealConfigFs;
    let (id, _) = add_identity(
        &cfg_fs,
        &root.paths,
        "work",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "seed-work",
    )
    .expect("add work identity");
    id
}

fn make_farm_runtime<'a>(
    root: &'a TempRoot,
    farm_fs: &'a RealFarmFs,
    now: &'a dyn Fn() -> f64,
    sleep_f64: &'a dyn Fn(f64),
) -> FarmRuntime<'a> {
    FarmRuntime {
        fs: farm_fs,
        claude_home: root.claude_home.to_string_lossy().into_owned(),
        home: root.home.to_string_lossy().into_owned(),
        cwd: root.cwd.to_string_lossy().into_owned(),
        branch: Some("main".to_owned()),
        branch_detached: Some(false),
        classification_defaults: shipped_map(),
        classification_overlay: None,
        now_ms: now,
        unique_suffix: "e2e".to_owned(),
        pid: std::process::id(),
        is_running: &never_running,
        sleep_u64: &no_sleep,
        sleep_f64,
        stale_after_ms: None,
        retry_delay_ms: None,
        max_attempts: None,
    }
}

// ===========================================================================
// 1. RealFarmFs & RealConfigFs disk ops, farm resync & swap recovery
// ===========================================================================

#[test]
fn real_farm_fs_symlinks_permissions_exclusive_and_hash() {
    let root = TempRoot::new("farmfs");
    let farm_fs = RealFarmFs::new();

    let src_dir = root.base.join("tree");
    let real_file = src_dir.join("notes.txt");
    farm_fs.mkdirp(&src_dir.to_string_lossy()).unwrap();
    farm_fs
        .write_file_utf8(&real_file.to_string_lossy(), "hello rust farm\n")
        .unwrap();

    let expected_hash = hex(&sha256(b"hello rust farm\n"));
    assert_eq!(
        farm_fs.hash_file(&real_file.to_string_lossy()).unwrap(),
        Some(expected_hash)
    );
    assert_eq!(farm_fs.hash_file(&src_dir.to_string_lossy()).unwrap(), None);

    let live_link = src_dir.join("live-link");
    let dangling_link = src_dir.join("dangling-link");
    farm_fs
        .symlink("notes.txt", &live_link.to_string_lossy())
        .unwrap();
    farm_fs
        .symlink("missing-target", &dangling_link.to_string_lossy())
        .unwrap();

    assert_eq!(
        farm_fs
            .lstat(&live_link.to_string_lossy())
            .unwrap()
            .expect("live lstat")
            .kind,
        FarmNodeKind::Symlink
    );
    assert!(farm_fs.resolves(&live_link.to_string_lossy()).unwrap());

    assert_eq!(
        farm_fs
            .lstat(&dangling_link.to_string_lossy())
            .unwrap()
            .expect("dangling lstat")
            .kind,
        FarmNodeKind::Symlink
    );
    assert!(!farm_fs.resolves(&dangling_link.to_string_lossy()).unwrap());
    assert!(
        farm_fs
            .lstat(&src_dir.join("nope").to_string_lossy())
            .unwrap()
            .is_none()
    );

    // copy_recursive must preserve symlinks verbatim rather than dereferencing.
    let copied_dir = root.base.join("copied");
    farm_fs
        .copy_recursive(&src_dir.to_string_lossy(), &copied_dir.to_string_lossy())
        .unwrap();
    assert_eq!(
        std::fs::read_link(copied_dir.join("live-link")).expect("read live symlink"),
        PathBuf::from("notes.txt")
    );
    assert_eq!(
        std::fs::read_link(copied_dir.join("dangling-link")).expect("read dangling symlink"),
        PathBuf::from("missing-target")
    );

    // Atomic O_EXCL write_file_exclusive succeeds once then refuses overwrite.
    let excl = root.base.join("excl.lock");
    assert!(
        farm_fs
            .write_file_exclusive(&excl.to_string_lossy(), "first")
            .unwrap()
    );
    assert!(
        !farm_fs
            .write_file_exclusive(&excl.to_string_lossy(), "second")
            .unwrap()
    );
    assert_eq!(
        farm_fs.read_file_utf8(&excl.to_string_lossy()).unwrap(),
        Some("first".to_owned())
    );

    #[cfg(unix)]
    {
        let cfg_fs = RealConfigFs;
        let priv_dir = root.base.join("priv-dir");
        let priv_file = priv_dir.join("secret.json");
        farm_fs.mkdir_private(&priv_dir.to_string_lossy()).unwrap();
        farm_fs
            .write_file_private(&priv_file.to_string_lossy(), "{\"ok\":true}", true)
            .unwrap();
        let dir_mode = std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&priv_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let cfg_dir = root.base.join("cfg-priv");
        let cfg_file = cfg_dir.join("cfg.json");
        cfg_fs.create_dir_private(&cfg_dir).unwrap();
        cfg_fs.write_private(&cfg_file, "{}", false).unwrap();
        assert_eq!(
            std::fs::metadata(&cfg_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&cfg_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            cfg_fs.lstat_kind(&cfg_file).unwrap(),
            Some(FsEntryKind::File)
        );
    }
}

#[test]
fn real_resync_farm_and_interrupted_swap_recovery() {
    let root = TempRoot::new("resync-recover");
    let farm_fs = RealFarmFs::new();
    let cfg_fs = RealConfigFs;
    let id = seeded_work_identity(&root);

    std::fs::write(root.claude_home.join("CLAUDE.md"), "# User Instructions\n").unwrap();
    std::fs::write(
        root.claude_home.join("settings.json"),
        "{\"theme\":\"dark\"}",
    )
    .unwrap();
    std::fs::create_dir_all(root.claude_home.join("telemetry")).unwrap();
    std::fs::write(
        root.claude_home.join("telemetry").join("trace.log"),
        "noise\n",
    )
    .unwrap();

    let env = root.base_env();
    let is_readable = |d: &str| std::fs::read_dir(d).is_ok();
    let loaded = load_cascade_sources(
        &agent_shim_core::launcher_core::identity::LoadCascadeSourcesParams {
            fs: &cfg_fs,
            paths: &root.paths,
            home: &root.home.to_string_lossy(),
            cwd: &root.cwd.to_string_lossy(),
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile: None,
            cli_override: None,
        },
    )
    .unwrap();
    let load_profile = |_: &str| None;
    let cascade = loaded.as_cascade_input(&load_profile);
    let _assembled = assemble_cascade(&cascade);
    let now = fixed_now(1_700_000_000_000.0);

    let res = resync_farm(&ResyncFarmParams {
        fs: &farm_fs,
        identities_dir: &root.paths.identities_dir,
        identity: &id,
        config_profile: None,
        claude_home: &root.claude_home.to_string_lossy(),
        home: &root.home.to_string_lossy(),
        cwd: &root.cwd.to_string_lossy(),
        env: &env,
        branch: Some("main".to_owned()),
        branch_detached: Some(false),
        cascade: &cascade,
        classification: ClassificationPair {
            defaults: &shipped_map(),
            overlay: None,
        },
        now: &now,
        unique_suffix: "t1",
        identity_exists: None,
        lock: FarmLockOptions {
            pid: std::process::id(),
            token: "tok-resync",
            is_running: &never_running,
            sleep: &no_sleep,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        },
    })
    .expect("resync_farm");

    assert!(!res.no_op);
    let farm_dir = PathBuf::from(&root.paths.identities_dir).join(&id);
    assert_eq!(
        farm_fs
            .lstat(&farm_dir.join("CLAUDE.md").to_string_lossy())
            .unwrap()
            .unwrap()
            .kind,
        FarmNodeKind::Symlink
    );
    assert_eq!(
        farm_fs
            .lstat(&farm_dir.join("settings.json").to_string_lossy())
            .unwrap()
            .unwrap()
            .kind,
        FarmNodeKind::Symlink
    );
    // `telemetry` defaults to runtime -> hidden
    assert!(
        farm_fs
            .lstat(&farm_dir.join("telemetry").to_string_lossy())
            .unwrap()
            .is_none()
    );
    assert!(farm_dir.join(".agent-shim-farm.json").exists());

    // Simulate interrupted swap: scratch left behind + live farm renamed to `.previous.*`.
    let ids_dir = PathBuf::from(&root.paths.identities_dir);
    let scratch_dir = ids_dir.join(format!(
        ".{id}.scratch.99.00000000-0000-4000-8000-000000000001"
    ));
    let previous_dir = ids_dir.join(format!(
        ".{id}.previous.99.00000000-0000-4000-8000-000000000002"
    ));
    std::fs::create_dir_all(&scratch_dir).unwrap();
    std::fs::write(scratch_dir.join("leftover"), "abandoned").unwrap();
    std::fs::rename(&farm_dir, &previous_dir).unwrap();
    assert!(!farm_dir.exists());

    let mut warns = Vec::new();
    recover_farm_warning(
        &RecoverFarmParams {
            fs: &farm_fs,
            identities_dir: &root.paths.identities_dir,
            identity: &id,
            now: &now,
            lock: FarmLockOptions {
                pid: std::process::id(),
                token: "tok-recover",
                is_running: &never_running,
                sleep: &no_sleep,
                stale_after_ms: None,
                retry_delay_ms: None,
                max_attempts: None,
            },
            classification: Some(ClassificationPair {
                defaults: &shipped_map(),
                overlay: None,
            }),
        },
        &mut |msg| warns.push(msg.to_owned()),
    )
    .expect("recover_farm_warning");

    assert!(!scratch_dir.exists());
    assert!(farm_dir.join("identity.json").exists());
    assert!(warns.iter().any(|w| w.contains("FARM_SWAP_RECOVERED")));
}

// ===========================================================================
// 2. with_identity_names_lock & refuse_launch_loop
// ===========================================================================

#[test]
fn identity_names_lock_contention_release_and_launch_loop_guard() {
    let root = TempRoot::new("names-lock");
    let farm_fs = RealFarmFs::new();
    let now = fixed_now(1_700_000_000_000.0);
    let always_running = |_pid: u32| true;

    let ports_holder = IdentityNamesLockPorts {
        fs: &farm_fs,
        now_ms: &now,
        pid: std::process::id(),
        token: "holder-tok",
        is_running: &always_running,
        sleep: &no_sleep,
        max_attempts: Some(1),
    };
    let ports_contender = IdentityNamesLockPorts {
        fs: &farm_fs,
        now_ms: &now,
        pid: std::process::id() + 1,
        token: "contender-tok",
        is_running: &always_running,
        sleep: &no_sleep,
        max_attempts: Some(1),
    };

    let lock_file = PathBuf::from(&root.paths.root).join(".identity-names.lock");
    let inside = with_identity_names_lock(&root.paths, &ports_holder, || {
        assert!(lock_file.exists());
        let contested = acquire_identity_names_lock(&root.paths, &ports_contender);
        assert!(matches!(contested, Err(IdentityLockError::Busy { .. })));
        42
    })
    .expect("with_identity_names_lock");
    assert_eq!(inside, 42);
    assert!(!lock_file.exists());

    // Once released, contender succeeds cleanly.
    let handle = acquire_identity_names_lock(&root.paths, &ports_contender)
        .expect("contender succeeds after release");
    handle.release(&farm_fs).unwrap();
    assert!(!lock_file.exists());

    // Launch loop guard checks PPID match.
    let env_same = mark_launched_child(&BTreeMap::new(), 777);
    assert!(refuse_launch_loop(&env_same, 777).is_err());
    assert!(refuse_launch_loop(&env_same, 778).is_ok());
    assert!(
        refuse_launch_loop(
            &BTreeMap::from([(AGENT_SHIM_LAUNCHER_PID.to_owned(), "777".to_owned())]),
            777
        )
        .is_err()
    );
}

// ===========================================================================
// 3. Claude launch lifecycle, escape hatch, guards, rollback, hold, pool
// ===========================================================================

#[test]
fn claude_native_passthrough_and_conflicts() {
    let root = TempRoot::new("native");
    let fake_bin = root.make_fake_binary("claude");
    let env = root.base_env();
    let resolve_bin = |_pinned: Option<&str>| {
        Ok(DiscoveredClaudeBinary {
            path: fake_bin.clone(),
            source: VersionSource::Path,
            version: Some("2.1.335".to_owned()),
        })
    };

    let argv_ok = vec!["--native".to_owned(), "-p".to_owned(), "hello".to_owned()];
    let parsed_ok = parse_launcher_argv(&argv_ok).unwrap();
    let spawn = FakeSpawn::new(0);
    let code = run_native_launch(&parsed_ok, &env, &resolve_bin, &spawn).unwrap();
    assert_eq!(code, 0);
    let calls = spawn.recorded();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].bin, fake_bin);
    assert_eq!(calls[0].args, vec!["-p", "hello"]);
    assert_eq!(calls[0].env, env);

    // Combining --native with --headroom or @work fails with exit 2 and never spawns.
    for bad in [
        vec!["--native".to_owned(), "--headroom".to_owned()],
        vec!["@work".to_owned(), "--native".to_owned()],
    ] {
        let parsed_bad = parse_launcher_argv(&bad).unwrap();
        let err = run_native_launch(&parsed_bad, &env, &resolve_bin, &spawn).unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }
    assert_eq!(spawn.recorded().len(), 1);
}

#[test]
fn claude_config_dir_escape_hatch_vs_explicit_identity_override() {
    let root = TempRoot::new("escape-hatch");
    let cfg_fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let _id = seeded_work_identity(&root);
    let fake_bin = root.make_fake_binary("claude");
    let custom_dir = root.base.join("custom-claude-config");
    std::fs::create_dir_all(&custom_dir).unwrap();

    let mut env = root.base_env();
    env.insert(
        "CLAUDE_CONFIG_DIR".to_owned(),
        custom_dir.to_string_lossy().into_owned(),
    );

    let now = fixed_now(1_700_000_000_000.0);
    let farm = make_farm_runtime(&root, &farm_fs, &now, &no_sleep_f64);
    let log = RecordingLogPort::new();
    let resolve_bin = |_p: Option<&str>| {
        Ok(DiscoveredClaudeBinary {
            path: fake_bin.clone(),
            source: VersionSource::Path,
            version: Some("2.1.335".to_owned()),
        })
    };

    // Without explicit @work, CLAUDE_CONFIG_DIR is an escape hatch.
    let escape_argv: Vec<String> = Vec::new();
    let res_escape = resolve_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &escape_argv,
        is_pid_alive: &never_running,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: None,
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
    .expect("resolve escape hatch");
    assert!(res_escape.decision.config_dir_escape_hatch);
    assert_eq!(res_escape.decision.identity, None);
    assert_eq!(
        res_escape.decision.config_dir,
        Some(custom_dir.to_string_lossy().into_owned())
    );
    assert!(dir_entries(Path::new(&root.paths.launches_dir)).is_empty());

    // With explicit @work, @work supersedes CLAUDE_CONFIG_DIR and logs a warning.
    let fd = FakeFrontDoor::new(root.paths.frontdoor_ca_cert_file.clone());
    let hr = FakeHeadroom::new(join_path(&root.paths.headroom_socket_dir, "hr.sock"));
    let explicit_argv = vec!["@work".to_owned()];
    let plan = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &explicit_argv,
        is_pid_alive: &never_running,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: Some(&fd),
        headroom: Some(&hr),
        credentials: None,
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
    .expect("prepare explicit @work");
    assert!(!plan.decision.config_dir_escape_hatch);
    assert_eq!(plan.decision.identity.as_deref(), Some("work"));
    assert!(
        log.warnings()
            .iter()
            .any(|w| w.contains("CLAUDE_CONFIG_DIR"))
    );
    plan.release();
}

#[test]
fn claude_prepare_and_run_launch_plan_full_lifecycle() {
    let root = TempRoot::new("lifecycle");
    let cfg_fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let id = seeded_work_identity(&root);
    let fake_bin = root.make_fake_binary("claude");

    std::fs::write(root.claude_home.join("CLAUDE.md"), "# Team Rules\n").unwrap();
    let mut env = root.base_env();
    // Provider routing populates ANTHROPIC_BASE_URL + frontdoor + headroom headers.
    add_provider(
        &cfg_fs,
        &root.paths,
        "custom",
        &json!({
            "kind": "http",
            "displayName": "Custom Provider",
            "baseUrl": "https://api.example.test",
            "target": "bearer",
            "sources": [{ "literal": "sk-prov-secret" }]
        }),
        &parse_url,
        10,
        "seed-prov",
    )
    .expect("add provider");

    let now = fixed_now(1_700_000_000_000.0);
    let farm = make_farm_runtime(&root, &farm_fs, &now, &no_sleep_f64);
    let log = RecordingLogPort::new();
    let fd = FakeFrontDoor::new(root.paths.frontdoor_ca_cert_file.clone());
    let hr = FakeHeadroom::new(join_path(&root.paths.headroom_socket_dir, "hr.sock"));
    let creds = RealCredentialPort::with_cache(
        root.paths.clone(),
        root.home.to_string_lossy().into_owned(),
    );
    let resolve_bin = |_p: Option<&str>| {
        Ok(DiscoveredClaudeBinary {
            path: fake_bin.clone(),
            source: VersionSource::Path,
            version: Some("2.1.335".to_owned()),
        })
    };

    let argv = vec![
        "@work".to_owned(),
        "--provider".to_owned(),
        "custom".to_owned(),
        "--headroom".to_owned(),
        "--track-usage".to_owned(),
        "-p".to_owned(),
        "hi".to_owned(),
    ];

    // resolve_launch dry-run touches neither disk nor daemons.
    let dry = resolve_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &argv,
        is_pid_alive: &never_running,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: None,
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
    .expect("resolve_launch");
    assert!(dry.routing_front_door);
    assert!(dry.routing_headroom);
    assert!(dry.environment.contains(&"HTTPS_PROXY".to_owned()));
    assert_eq!(fd.ensured.load(Ordering::SeqCst), 0);
    assert!(dir_entries(Path::new(&root.paths.launches_dir)).is_empty());

    env.insert("CLAUDE_EXTRA_FLAGS".to_owned(), "--verbose".to_owned());
    let plan = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &argv,
        is_pid_alive: &never_running,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: Some(&fd),
        headroom: Some(&hr),
        credentials: Some(&creds),
        probe_reachability: false,
        allow_missing_config_profile: false,
        update_mode: Some("off"),
        update_hook: None,
        supervised: None,
        hold: Some(FakeHold::continuing()),
        has_stored_login: None,
        has_usable_login: None,
        stage_control_plugin: None,
        provider_targets: None,
        session_id_override: None,
    })
    .expect("prepare_launch");

    let farm_dir = join_path(&root.paths.identities_dir, &id);
    assert_eq!(
        farm_fs
            .lstat(&join_path(&farm_dir, "CLAUDE.md"))
            .unwrap()
            .unwrap()
            .kind,
        FarmNodeKind::Symlink
    );
    assert_eq!(fd.ensured.load(Ordering::SeqCst), 1);
    assert_eq!(hr.ensured.load(Ordering::SeqCst), 1);
    assert!(!dir_entries(Path::new(&root.paths.launches_dir)).is_empty());

    assert!(plan.env.contains_key("AGENT_SHIM_INJECTED"));
    assert_eq!(
        plan.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(farm_dir.as_str())
    );
    assert!(
        plan.env
            .get("HTTPS_PROXY")
            .is_some_and(|v| v.contains("43124"))
    );
    assert_eq!(
        plan.env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
        Some(root.paths.frontdoor_ca_cert_file.as_str())
    );
    assert!(!plan.env.contains_key("ANTHROPIC_BASE_URL"));
    assert_eq!(
        plan.env.get("AGENT_SHIM_PROVIDER").map(String::as_str),
        Some("Custom Provider")
    );
    let headers = plan
        .env
        .get("ANTHROPIC_CUSTOM_HEADERS")
        .expect("custom headers");
    assert!(headers.contains("x-agent-shim-headroom: 1"));
    assert!(headers.contains("x-agent-shim-provider: custom"));
    assert!(headers.contains("x-agent-shim-session:"));

    let spawn = FakeSpawn::new(7);
    let code = run_launch_plan(plan, &spawn).expect("run_launch_plan");
    assert_eq!(code, 7);
    assert_eq!(spawn.recorded().len(), 1);
    assert_eq!(fd.released.load(Ordering::SeqCst), 1);
    assert_eq!(hr.released.load(Ordering::SeqCst), 1);
    assert!(dir_entries(Path::new(&root.paths.launches_dir)).is_empty());
}

#[test]
fn claude_ambient_guard_and_provider_alias_missing_credential_exit_64() {
    let root = TempRoot::new("guards-exit64");
    let cfg_fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let _id = seeded_work_identity(&root);
    let fake_bin = root.make_fake_binary("claude");
    let now = fixed_now(1_700_000_000_000.0);
    let farm = make_farm_runtime(&root, &farm_fs, &now, &no_sleep_f64);
    let resolve_bin = |_p: Option<&str>| {
        Ok(DiscoveredClaudeBinary {
            path: fake_bin.clone(),
            source: VersionSource::Path,
            version: Some("2.1.335".to_owned()),
        })
    };

    // Ambient ANTHROPIC_API_KEY triggers refusal when allowAmbientCredential = false.
    let mut ambient_env = root.base_env();
    ambient_env.insert(
        "ANTHROPIC_API_KEY".to_owned(),
        concat!("sk-", "ant-ambient-leak").to_owned(),
    );
    let log = RecordingLogPort::new();
    let err_amb = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &ambient_env,
        argv: &["@work".to_owned()],
        is_pid_alive: &never_running,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: None,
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
    .unwrap_err();
    assert_eq!(err_amb.exit_code(), 1);
    assert!(dir_entries(Path::new(&root.paths.launches_dir)).is_empty());

    // Provider alias + routed tier referencing that alias triggers missing credential exit 64.
    add_provider(
        &cfg_fs,
        &root.paths,
        "zai_new",
        &json!({
            "kind": "http",
            "displayName": "ZAI New",
            "baseUrl": "https://zai.example.test",
            "target": "bearer",
            "sources": [{ "env": "AGENT_SHIM_MISSING_ZAI_E2E_KEY" }]
        }),
        &parse_url,
        10,
        "seed-zai",
    )
    .expect("add zai_new");
    let aliases = BTreeMap::from([("zai".to_owned(), "zai_new".to_owned())]);
    write_provider_aliases(&cfg_fs, &root.paths, &aliases, 10, "alias-tok").expect("write alias");
    let creds = RealCredentialPort::with_cache(
        root.paths.clone(),
        root.home.to_string_lossy().into_owned(),
    );
    let clean_env = root.base_env();

    // Alias `--provider zai` resolves to `zai_new` and fails with exit 64 on missing key.
    let err_alias = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &clean_env,
        argv: &[
            "@work".to_owned(),
            "--provider".to_owned(),
            "zai".to_owned(),
        ],
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: Some(&creds),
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
    .unwrap_err();
    assert_eq!(err_alias.exit_code(), CREDENTIAL_UNAVAILABLE_EXIT);

    // Routed tier `zai_new/glm-4` also fails preflight with exit 64.
    let mut tiers = Map::new();
    tiers.insert(
        "sonnet".to_owned(),
        Value::String("zai_new/glm-4".to_owned()),
    );
    let models_obj = Value::Object(Map::from_iter([("tiers".to_owned(), Value::Object(tiers))]));
    write_models(
        &cfg_fs,
        &root.paths,
        Some(&models_obj),
        &is_time_zone,
        10,
        "global-models",
    )
    .expect("write global models");

    let argv_routed = vec!["@work".to_owned()];
    let err_cred = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &clean_env,
        argv: &argv_routed,
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: Some(&creds),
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
    .unwrap_err();
    assert_eq!(err_cred.exit_code(), CREDENTIAL_UNAVAILABLE_EXIT);
}

#[test]
fn claude_mid_prepare_rollback_and_pause_cancellation() {
    let root = TempRoot::new("rollback-pause");
    let cfg_fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let _id = seeded_work_identity(&root);
    let fake_bin = root.make_fake_binary("claude");
    let env = root.base_env();
    let now = fixed_now(1_700_000_000_000.0);
    let farm = make_farm_runtime(&root, &farm_fs, &now, &no_sleep_f64);
    let resolve_bin = |_p: Option<&str>| {
        Ok(DiscoveredClaudeBinary {
            path: fake_bin.clone(),
            source: VersionSource::Path,
            version: Some("2.1.335".to_owned()),
        })
    };

    // Case A: Headroom fails after FrontDoor succeeded -> frontdoor & launch record rolled back.
    let fd_fail = FakeFrontDoor::new(root.paths.frontdoor_ca_cert_file.clone());
    let hr_fail = FakeHeadroom::failing("headroom socket failed");
    let err = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &["@work".to_owned(), "--headroom".to_owned()],
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: Some(&fd_fail),
        headroom: Some(&hr_fail),
        credentials: None,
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
    .unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert_eq!(fd_fail.ensured.load(Ordering::SeqCst), 1);
    assert_eq!(fd_fail.released.load(Ordering::SeqCst), 1);
    assert!(dir_entries(Path::new(&root.paths.launches_dir)).is_empty());

    // Case B: --pause cancelled via HoldPort returns exit 130, does not spawn, releases all.
    let fd_ok = FakeFrontDoor::new(root.paths.frontdoor_ca_cert_file.clone());
    let hr_ok = FakeHeadroom::new(join_path(&root.paths.headroom_socket_dir, "hr.sock"));
    let hold_cancel = FakeHold::interrupting();
    let plan = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &[
            "@work".to_owned(),
            "--headroom".to_owned(),
            "--pause".to_owned(),
        ],
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: None,
        farm: Some(&farm),
        names_lock: None,
        frontdoor: Some(&fd_ok),
        headroom: Some(&hr_ok),
        credentials: None,
        probe_reachability: false,
        allow_missing_config_profile: false,
        update_mode: Some("off"),
        update_hook: None,
        supervised: None,
        hold: Some(Arc::clone(&hold_cancel) as Arc<dyn HoldPort + Send + Sync>),
        has_stored_login: None,
        has_usable_login: None,
        stage_control_plugin: None,
        provider_targets: None,
        session_id_override: None,
    })
    .expect("prepare paused launch");
    assert!(!dir_entries(Path::new(&root.paths.launches_dir)).is_empty());
    let spawn = FakeSpawn::new(0);
    let code = run_launch_plan(plan, &spawn).expect("run_launch_plan cancelled");
    assert_eq!(code, LAUNCH_CANCELLED_EXIT);
    assert_eq!(hold_cancel.waited.load(Ordering::SeqCst), 1);
    assert!(spawn.recorded().is_empty());
    assert_eq!(fd_ok.released.load(Ordering::SeqCst), 1);
    assert_eq!(hr_ok.released.load(Ordering::SeqCst), 1);
    assert!(dir_entries(Path::new(&root.paths.launches_dir)).is_empty());
}

#[test]
fn claude_pool_pick_sticky_wait_retry_and_refresh_stale() {
    let root = TempRoot::new("pool");
    let cfg_fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let fake_bin = root.make_fake_binary("claude");
    let env = root.base_env();

    let (id_alpha, _) = add_identity(
        &cfg_fs,
        &root.paths,
        "alpha",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "t-a",
    )
    .unwrap();
    let (id_beta, _) = add_identity(
        &cfg_fs,
        &root.paths,
        "beta",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "t-b",
    )
    .unwrap();
    add_pool(
        &cfg_fs,
        &root.paths,
        "team",
        &[
            Value::String("alpha".to_owned()),
            Value::String("beta".to_owned()),
        ],
        &PoolPolicy::default(),
        &is_time_zone,
        10,
        "t-pool",
    )
    .unwrap();

    let pools = BTreeMap::from([(
        "team".to_owned(),
        PoolDefinition {
            identities: vec![
                Value::String("alpha".to_owned()),
                Value::String("beta".to_owned()),
            ],
            preference: agent_shim_core::usage::pick::RankPreference::Score,
        },
    )]);

    let t0 = 1_700_000_000_000.0;
    let now_cell = Arc::new(Mutex::new(t0));
    let now_for_store = Arc::clone(&now_cell);
    let get_now = || *now_for_store.lock().unwrap();
    let read_acct = |_id: &str| Ok(None);
    let noop_log = |_msg: &str| {};
    let store = UsageStore::new(
        &cfg_fs,
        &root.paths,
        std::process::id(),
        &get_now,
        &read_acct,
        &noop_log,
    );

    let make_rl = |obs: f64, util: f64, status: &str, resets_ms: f64| RateLimitState {
        observed_at: iso_of(obs).unwrap(),
        headers: BTreeMap::new(),
        unified: Some(UnifiedRateLimit {
            status: Some(status.to_owned()),
            five_hour: Some(QuotaWindow {
                utilization: Some(util),
                resets_at: iso_of(resets_ms),
                status: Some(status.to_owned()),
                grace_utilization: None,
            }),
            reset_at: iso_of(resets_ms),
            ..Default::default()
        }),
        plan_windows_unavailable_at: None,
    };

    // alpha has 10% utilisation, beta has 90% utilisation -> picks alpha.
    store
        .record_rate_limit(
            &id_alpha,
            ANTHROPIC_PROVIDER,
            make_rl(t0 - 1_000.0, 0.10, "allowed", t0 + 3_600_000.0),
        )
        .unwrap();
    store
        .record_rate_limit(
            &id_beta,
            ANTHROPIC_PROVIDER,
            make_rl(t0 - 1_000.0, 0.90, "allowed_warning", t0 + 3_600_000.0),
        )
        .unwrap();

    let resolve_bin = |_p: Option<&str>| {
        Ok(DiscoveredClaudeBinary {
            path: fake_bin.clone(),
            source: VersionSource::Path,
            version: Some("2.1.335".to_owned()),
        })
    };
    let farm = make_farm_runtime(&root, &farm_fs, &get_now, &no_sleep_f64);
    let has_login = |_fid: &str| Ok(true);
    let res_score = resolve_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &["@pool:team".to_owned()],
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: Some(&pools),
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: None,
        probe_reachability: false,
        allow_missing_config_profile: false,
        update_mode: Some("off"),
        update_hook: None,
        supervised: None,
        hold: None,
        has_stored_login: Some(&has_login),
        has_usable_login: None,
        stage_control_plugin: None,
        provider_targets: None,
        session_id_override: None,
    })
    .expect("score pick");
    assert_eq!(res_score.decision.identity.as_deref(), Some("alpha"));

    // Sticky pick on cwd keeps resuming session on beta while beta is still allowed.
    record_sticky_pick(
        &cfg_fs,
        Path::new(&root.paths.usage_picks_file),
        &root.cwd.to_string_lossy(),
        "beta",
        t0,
    )
    .unwrap();
    let res_sticky = resolve_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &[
            "@pool:team".to_owned(),
            "--resume".to_owned(),
            "sess-1".to_owned(),
        ],
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: Some(&pools),
        farm: Some(&farm),
        names_lock: None,
        frontdoor: None,
        headroom: None,
        credentials: None,
        probe_reachability: false,
        allow_missing_config_profile: false,
        update_mode: Some("off"),
        update_hook: None,
        supervised: None,
        hold: None,
        has_stored_login: Some(&has_login),
        has_usable_login: None,
        stage_control_plugin: None,
        provider_targets: None,
        session_id_override: None,
    })
    .expect("sticky pick");
    assert_eq!(res_sticky.decision.identity.as_deref(), Some("beta"));

    // --wait loop: mark both alpha and beta exhausted until t0 + 60_000, then advance clock on sleep.
    let reset_at = t0 + 60_000.0;
    store
        .record_rate_limit(
            &id_alpha,
            ANTHROPIC_PROVIDER,
            make_rl(t0, 1.0, "rejected", reset_at),
        )
        .unwrap();
    store
        .record_rate_limit(
            &id_beta,
            ANTHROPIC_PROVIDER,
            make_rl(t0, 1.0, "rejected", reset_at + 300_000.0),
        )
        .unwrap();

    let waited_calls = Arc::new(AtomicUsize::new(0));
    let waited_clone = Arc::clone(&waited_calls);
    let now_for_sleep = Arc::clone(&now_cell);
    let wait_paths = root.paths.clone();
    let wait_alpha = id_alpha.clone();
    let advance_sleep = move |_ms: f64| {
        waited_clone.fetch_add(1, Ordering::SeqCst);
        let next_t = t0 + 120_000.0;
        *now_for_sleep.lock().unwrap() = next_t;
        let rl_fresh = make_rl(next_t, 0.0, "allowed", next_t + 18_000_000.0);
        let now_local = move || next_t;
        let s = UsageStore::new(
            &cfg_fs,
            &wait_paths,
            std::process::id(),
            &now_local,
            &read_acct,
            &noop_log,
        );
        s.record_rate_limit(&wait_alpha, ANTHROPIC_PROVIDER, rl_fresh)
            .unwrap();
    };
    let farm_wait = make_farm_runtime(&root, &farm_fs, &get_now, &advance_sleep);
    let fd = FakeFrontDoor::new(root.paths.frontdoor_ca_cert_file.clone());
    let plan_wait = prepare_launch(&PrepareLaunchParams {
        paths: &root.paths,
        fs: &cfg_fs,
        env: &env,
        argv: &["@pool:team".to_owned(), "--wait".to_owned()],
        is_pid_alive: &never_running,
        log: &RecordingLogPort::new(),
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: None,
        directory_rule_config_profile: None,
        cli_flag_config_profile: None,
        global_default_config_profile: None,
        pools: Some(&pools),
        farm: Some(&farm_wait),
        names_lock: None,
        frontdoor: Some(&fd),
        headroom: None,
        credentials: None,
        probe_reachability: false,
        allow_missing_config_profile: false,
        update_mode: Some("off"),
        update_hook: None,
        supervised: None,
        hold: None,
        has_stored_login: Some(&has_login),
        has_usable_login: None,
        stage_control_plugin: None,
        provider_targets: None,
        session_id_override: None,
    })
    .expect("wait retry picks alpha");
    assert_eq!(waited_calls.load(Ordering::SeqCst), 1);
    assert_eq!(plan_wait.decision.identity.as_deref(), Some("alpha"));
    plan_wait.release();

    // refresh_stale_pool_members skips fresh beta & provider gamma, probing only stale alpha.
    let (_id_gamma, _) = add_identity(
        &cfg_fs,
        &root.paths,
        "gamma",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "t-g",
    )
    .unwrap();
    let t_refresh = t0 + 1_000_000.0;
    *now_cell.lock().unwrap() = t_refresh;
    store
        .record_rate_limit(
            &id_alpha,
            ANTHROPIC_PROVIDER,
            make_rl(
                t_refresh - 900_000.0,
                0.40,
                "allowed",
                t_refresh + 3_600_000.0,
            ),
        )
        .unwrap();
    store
        .record_rate_limit(
            &id_beta,
            ANTHROPIC_PROVIDER,
            make_rl(
                t_refresh - 5_000.0,
                0.15,
                "allowed",
                t_refresh + 3_600_000.0,
            ),
        )
        .unwrap();

    let probed = Arc::new(Mutex::new(Vec::<String>::new()));
    let probed_ref = Arc::clone(&probed);
    let probe_fn: AnthropicUsageProbeFn = Arc::new(move |identity: String| {
        let out = Arc::clone(&probed_ref);
        Box::pin(async move {
            out.lock().unwrap().push(identity);
            Ok(Some(UnifiedRateLimit {
                status: Some("allowed".to_owned()),
                five_hour: Some(QuotaWindow {
                    utilization: Some(0.25),
                    resets_at: iso_of(t_refresh + 3_600_000.0),
                    status: Some("allowed".to_owned()),
                    grace_utilization: None,
                }),
                reset_at: iso_of(t_refresh + 3_600_000.0),
                ..Default::default()
            }))
        })
    });
    let rec_paths = root.paths.clone();
    let rec_fn: AnthropicRecordFn = Arc::new(move |identity: &str, rl: RateLimitState| {
        let fs_rec = RealConfigFs;
        let id = identity_id_of(&fs_rec, &rec_paths, identity)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing id for {identity}"))?;
        let now_rec = move || t_refresh;
        let acct_dir = PathBuf::from(&rec_paths.identities_dir);
        let read_a = move |iid: &str| read_account_metadata_strict(&fs_rec, &acct_dir, iid);
        let st = UsageStore::new(
            &fs_rec,
            &rec_paths,
            std::process::id(),
            &now_rec,
            &read_a,
            &noop_log,
        );
        st.record_rate_limit(&id, ANTHROPIC_PROVIDER, rl)
            .map(|_| ())
    });
    let refresher = AnthropicUsageRefresher::new(AnthropicUsageRefresherDeps {
        probe: probe_fn,
        record: rec_fn,
        now_ms: Arc::new(move || t_refresh),
        log: Arc::new(|_| {}),
        concurrency: 2,
    });
    let pools_json = Map::from_iter([(
        "team".to_owned(),
        json!({ "identities": ["alpha", "beta", "gamma"] }),
    )]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(refresh_stale_pool_members(
        &["team".to_owned()],
        &pools_json,
        &|ids| {
            let id_of_fn = |n: &str| identity_id_of(&cfg_fs, &root.paths, n).ok().flatten();
            let prov_of = |n: &str| {
                if n == "gamma" {
                    ProviderResolution::Provider("custom".to_owned())
                } else {
                    ProviderResolution::ClaudeAccount
                }
            };
            load_pool_members(
                &cfg_fs,
                &root.paths,
                ids,
                t_refresh,
                &id_of_fn,
                Some(&prov_of),
            )
        },
        &refresher,
    ));

    assert_eq!(probed.lock().unwrap().as_slice(), &["alpha".to_owned()]);
    let updated_alpha = read_usage_snapshot(
        &cfg_fs,
        Path::new(&root.paths.usage_snapshots_dir),
        &id_alpha,
    )
    .unwrap()
    .expect("alpha snapshot");
    let util = updated_alpha
        .providers
        .get(ANTHROPIC_PROVIDER)
        .and_then(|p| p.rate_limit.as_ref())
        .and_then(|r| r.unified.as_ref())
        .and_then(|u| u.five_hour.as_ref())
        .and_then(|w| w.utilization);
    assert_eq!(util, Some(0.25));
}

// ===========================================================================
// 4. ScriptedPrompts wizards and interactive identity picker
// ===========================================================================

#[test]
fn scripted_prompts_wizards_and_identity_picker() {
    let root = TempRoot::new("wizards-picker");
    let cfg_fs = RealConfigFs;
    let kc = FakeKeychainCheck;

    // Invalid name fails upfront.
    let prompts_unused = ScriptedPrompts::with_answers(Vec::new());
    let bad = run_identity_wizard(&prompts_unused, &cfg_fs, &root.paths, ".bad", &kc, false);
    // Refused as a failure and not a usage error, as `identity add` refuses the same name.
    assert!(matches!(bad, Err(LaunchError::Store(_))));

    // Cancel leaves store unchanged.
    let prompts_cancel = ScriptedPrompts::with_answers(vec![ScriptedAnswer::Select(
        PromptOutcome::Value("cancel".to_owned()),
    )]);
    assert!(
        !run_identity_wizard(&prompts_cancel, &cfg_fs, &root.paths, "alice", &kc, false).unwrap()
    );
    assert!(
        read_identity(&cfg_fs, &root.paths, "alice", &is_time_zone)
            .unwrap()
            .is_none()
    );

    // Confirm create + skip profile activates identity on disk.
    let prompts_ok = ScriptedPrompts::with_answers(vec![
        ScriptedAnswer::Select(PromptOutcome::Value("create".to_owned())),
        ScriptedAnswer::Select(PromptOutcome::Value("skip".to_owned())),
    ]);
    assert!(run_identity_wizard(&prompts_ok, &cfg_fs, &root.paths, "alice", &kc, true).unwrap());
    assert!(
        read_identity(&cfg_fs, &root.paths, "alice", &is_time_zone)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        std::fs::read_to_string(&root.paths.active_identity_file)
            .unwrap()
            .trim(),
        "alice"
    );

    // Check profile wizard multiselect receives shipped `history = true` default and writes selection.
    struct SpyPrompts {
        inner: ScriptedPrompts,
        seen_initial_values: Mutex<Vec<String>>,
    }
    impl PromptsPort for SpyPrompts {
        fn intro(&self, m: &str) {
            self.inner.intro(m);
        }
        fn outro(&self, m: &str) {
            self.inner.outro(m);
        }
        fn cancel(&self, m: &str) {
            self.inner.cancel(m);
        }
        fn select(&self, p: &SelectParams) -> std::io::Result<PromptOutcome<String>> {
            self.inner.select(p)
        }
        fn multiselect(
            &self,
            p: &MultiselectParams,
        ) -> std::io::Result<PromptOutcome<Vec<String>>> {
            *self.seen_initial_values.lock().unwrap() = p.initial_values.clone();
            self.inner.multiselect(p)
        }
        fn text(&self, p: &TextParams<'_>) -> std::io::Result<PromptOutcome<String>> {
            self.inner.text(p)
        }
        fn confirm(&self, p: &ConfirmParams) -> std::io::Result<PromptOutcome<bool>> {
            self.inner.confirm(p)
        }
    }

    assert!(
        SHIPPED_CATEGORY_DEFAULTS
            .iter()
            .any(|(k, v)| *k == "history" && *v)
    );
    let spy = SpyPrompts {
        inner: ScriptedPrompts::with_answers(vec![
            ScriptedAnswer::Text(PromptOutcome::Value("dev".to_owned())),
            ScriptedAnswer::Multiselect(PromptOutcome::Value(vec![
                "knowledge".to_owned(),
                "history".to_owned(),
            ])),
        ]),
        seen_initial_values: Mutex::new(Vec::new()),
    };
    let res = run_profile_wizard(
        &spy,
        &cfg_fs,
        &root.paths,
        ProfileWizardMode::PromptNew {
            default_new_name: None,
        },
    )
    .unwrap()
    .expect("profile result");
    assert_eq!(res.name, "dev");
    assert!(res.created);
    assert!(
        spy.seen_initial_values
            .lock()
            .unwrap()
            .contains(&"history".to_owned())
    );
    let stored = read_profile(&cfg_fs, &root.paths, "dev")
        .unwrap()
        .expect("dev profile");
    assert_eq!(stored["categories"]["settings"], Value::Bool(false));
    assert!(stored["categories"].get("history").is_none());

    // Editing existing profile toggles `runtime` from shipped false -> explicit true.
    let edit_prof = ScriptedPrompts::with_answers(vec![ScriptedAnswer::Multiselect(
        PromptOutcome::Value(vec![
            "runtime".to_owned(),
            "history".to_owned(),
            "knowledge".to_owned(),
        ]),
    )]);
    let edited = run_profile_wizard(
        &edit_prof,
        &cfg_fs,
        &root.paths,
        ProfileWizardMode::Existing("dev".to_owned()),
    )
    .unwrap()
    .expect("edited profile");
    assert!(!edited.created);
    let stored_after = read_profile(&cfg_fs, &root.paths, "dev")
        .unwrap()
        .expect("dev profile after edit");
    assert_eq!(stored_after["categories"]["runtime"], Value::Bool(true));
    assert_eq!(stored_after["categories"]["settings"], Value::Bool(false));

    // Profile cancel on multiselect deletes newly created profile cleanly or aborts creation cleanly.
    let cancel_prof = ScriptedPrompts::with_answers(vec![
        ScriptedAnswer::Text(PromptOutcome::Value("aborted-prof".to_owned())),
        ScriptedAnswer::Multiselect(PromptOutcome::Cancelled),
    ]);
    assert!(
        run_profile_wizard(
            &cancel_prof,
            &cfg_fs,
            &root.paths,
            ProfileWizardMode::PromptNew {
                default_new_name: None,
            },
        )
        .unwrap()
        .is_none()
    );

    // Picker with ScriptedPrompts: Selected & Cancelled.
    add_identity(
        &cfg_fs,
        &root.paths,
        "bob",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "t-bob",
    )
    .unwrap();
    let parsed_pick = parse_launcher_argv(&["--pick".to_owned()]).unwrap();
    let decided_none = decide_identity(&DecideIdentityParams {
        env: &BTreeMap::new(),
        argv0_identity: None,
        directory_pinned_identity: None,
        read_active_identity_file: &|| None,
    })
    .unwrap();
    let pools = BTreeMap::new();
    let names = vec!["alice".to_owned(), "bob".to_owned()];
    let now = fixed_now(1_700_000_000_000.0);

    let pick_ok = ScriptedPrompts::with_answers(vec![ScriptedAnswer::Select(
        PromptOutcome::Value("bob".to_owned()),
    )]);
    let outcome_ok = run_identity_picker(&RunIdentityPickerParams {
        parsed: &parsed_pick,
        decision: &decided_none,
        interactive: true,
        paths: &root.paths,
        fs: &cfg_fs,
        pools: &pools,
        cwd: &root.cwd.to_string_lossy(),
        now_ms: &now,
        identity_names: &names,
        provider_of: None,
        prompts: &pick_ok,
    })
    .unwrap();
    assert_eq!(
        outcome_ok,
        PickerOutcome::Selected {
            selector: "bob".to_owned(),
        }
    );

    let pick_cancel =
        ScriptedPrompts::with_answers(vec![ScriptedAnswer::Select(PromptOutcome::Cancelled)]);
    let outcome_cancel = run_identity_picker(&RunIdentityPickerParams {
        parsed: &parsed_pick,
        decision: &decided_none,
        interactive: true,
        paths: &root.paths,
        fs: &cfg_fs,
        pools: &pools,
        cwd: &root.cwd.to_string_lossy(),
        now_ms: &now,
        identity_names: &names,
        provider_of: None,
        prompts: &pick_cancel,
    })
    .unwrap();
    assert_eq!(outcome_cancel, PickerOutcome::Cancelled);
}

// ===========================================================================
// 5. Codex launch orchestration, boundary args, guards, containment, farm sync
// ===========================================================================

#[test]
fn codex_launch_argv_checks_guards_and_farm_sync() {
    let parsed = parse_codex_argv(&[
        "@codex1".to_owned(),
        "--category".to_owned(),
        "settings".to_owned(),
        "-p".to_owned(),
        "gpt-5".to_owned(),
        "-c".to_owned(),
        "model=o3".to_owned(),
        "--".to_owned(),
        "--extra".to_owned(),
    ])
    .unwrap();
    assert_eq!(parsed.identity.as_deref(), Some("codex1"));
    assert_eq!(parsed.category_flags, vec!["settings"]);
    assert_eq!(
        parsed.rest,
        vec!["-p", "gpt-5", "-c", "model=o3", "--", "--extra"]
    );

    assert!(
        check_codex_config_args(&[
            "-c".to_owned(),
            "cli_auth_credentials_store=keyring".to_owned()
        ])
        .is_err()
    );
    assert!(check_codex_config_args(&["--config=sqlite_home=/tmp/x".to_owned()]).is_err());
    assert!(
        check_codex_config_args(&[
            "--".to_owned(),
            "-c".to_owned(),
            "sqlite_home=ok".to_owned()
        ])
        .is_ok()
    );

    let root = TempRoot::new("codex");
    let cfg_fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let fake_codex = root.make_fake_binary("codex");
    std::fs::write(root.codex_home.join("config.toml"), "model = \"o3\"\n").unwrap();

    // Seed a Claude identity and plant a marker scratch tree so we assert wrong-agent check runs BEFORE recovery.
    let (claude_id, _) = add_identity(
        &cfg_fs,
        &root.paths,
        "claude_only",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "tc",
    )
    .unwrap();
    let untouched_scratch = PathBuf::from(&root.paths.identities_dir).join(format!(
        ".{claude_id}.scratch.77.00000000-0000-4000-8000-000000000099"
    ));
    std::fs::create_dir_all(&untouched_scratch).unwrap();

    let (codex_id, _) = add_identity(
        &cfg_fs,
        &root.paths,
        "codex1",
        Some("codex"),
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "tx",
    )
    .unwrap();

    let env = root.base_env();
    let now = fixed_now(1_700_000_000_000.0);
    let resolve_codex = || Ok(fake_codex.clone());

    let wrong_agent = prepare_codex_launch(&CodexLaunchOptions {
        paths: &root.paths,
        argv: &["@claude_only".to_owned()],
        env: &env,
        cwd: &root.cwd.to_string_lossy(),
        home: &root.home.to_string_lossy(),
        fs: &farm_fs,
        config_fs: &cfg_fs,
        resolve_binary: &resolve_codex,
        now_ms: &now,
        pid: std::process::id(),
        is_running: &never_running,
        sleep_u64: &no_sleep,
        unique_suffix: "cx1",
        branch: Some("main"),
        branch_detached: Some(false),
        warn: &|_| {},
    });
    assert!(matches!(wrong_agent, Err(LaunchError::Usage(_))));
    assert!(untouched_scratch.exists());

    // Refuse Codex 5 ambient credentials unless opted in.
    for key in [
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "OPENAI_IDENTITY_TOKEN_FILE",
        "OPENAI_FEDERATION_RULE_ID",
    ] {
        let mut amb = env.clone();
        amb.insert(key.to_owned(), "secret-val".to_owned());
        let err = prepare_codex_launch(&CodexLaunchOptions {
            paths: &root.paths,
            argv: &["@codex1".to_owned()],
            env: &amb,
            cwd: &root.cwd.to_string_lossy(),
            home: &root.home.to_string_lossy(),
            fs: &farm_fs,
            config_fs: &cfg_fs,
            resolve_binary: &resolve_codex,
            now_ms: &now,
            pid: std::process::id(),
            is_running: &never_running,
            sleep_u64: &no_sleep,
            unique_suffix: "cx2",
            branch: Some("main"),
            branch_detached: Some(false),
            warn: &|_| {},
        })
        .unwrap_err();
        assert_eq!(err.exit_code(), 2, "expected UsageError exit 2 for {key}");
    }

    // Canonical home containment refusal when AGENT_SHIM_CODEX_HOME wraps farm_root.
    let mut contained_env = env.clone();
    contained_env.insert("AGENT_SHIM_CODEX_HOME".to_owned(), root.paths.root.clone());
    let err_contain = prepare_codex_launch(&CodexLaunchOptions {
        paths: &root.paths,
        argv: &["@codex1".to_owned()],
        env: &contained_env,
        cwd: &root.cwd.to_string_lossy(),
        home: &root.home.to_string_lossy(),
        fs: &farm_fs,
        config_fs: &cfg_fs,
        resolve_binary: &resolve_codex,
        now_ms: &now,
        pid: std::process::id(),
        is_running: &never_running,
        sleep_u64: &no_sleep,
        unique_suffix: "cx3",
        branch: Some("main"),
        branch_detached: Some(false),
        warn: &|_| {},
    })
    .unwrap_err();
    assert_eq!(err_contain.exit_code(), 2);

    // Clean happy path: resyncs under codex_categories(), injects -c args & env.
    let plan = prepare_codex_launch(&CodexLaunchOptions {
        paths: &root.paths,
        argv: &[
            "@codex1".to_owned(),
            "exec".to_owned(),
            "--status".to_owned(),
        ],
        env: &env,
        cwd: &root.cwd.to_string_lossy(),
        home: &root.home.to_string_lossy(),
        fs: &farm_fs,
        config_fs: &cfg_fs,
        resolve_binary: &resolve_codex,
        now_ms: &now,
        pid: std::process::id(),
        is_running: &never_running,
        sleep_u64: &no_sleep,
        unique_suffix: "cx4",
        branch: Some("main"),
        branch_detached: Some(false),
        warn: &|_| {},
    })
    .expect("prepare_codex_launch");

    let expected_farm = join_path(&root.paths.identities_dir, &codex_id);
    assert_eq!(plan.codex_home, expected_farm);
    assert_eq!(
        plan.env.get("CODEX_HOME").map(String::as_str),
        Some(expected_farm.as_str())
    );
    assert_eq!(
        plan.env.get("CODEX_SQLITE_HOME").map(String::as_str),
        Some(expected_farm.as_str())
    );
    assert_eq!(
        plan.env.get("AGENT_SHIM_IDENTITY").map(String::as_str),
        Some("codex1")
    );
    assert_eq!(
        farm_fs
            .lstat(&join_path(&expected_farm, "config.toml"))
            .unwrap()
            .unwrap()
            .kind,
        FarmNodeKind::Symlink
    );
    assert_eq!(plan.args[0], "-c");
    assert!(plan.args[1].contains("cli_auth_credentials_store"));
    assert_eq!(plan.args[2], "-c");
    assert!(plan.args[3].contains("sqlite_home"));
    assert_eq!(&plan.args[4..], &["exec".to_owned(), "--status".to_owned()]);
}

/// Refusals at each point a launch can be turned down once it holds something.
#[test]
fn a_refused_launch_leaves_no_names_lock_or_launch_record() {
    struct Refusal {
        name: &'static str,
        argv: &'static [&'static str],
        identity: Option<Value>,
        env: Option<(&'static str, &'static str)>,
        frontdoor: bool,
    }
    let refusal = |name, argv| Refusal {
        name,
        argv,
        identity: None,
        env: None,
        frontdoor: true,
    };
    let refusals = [
        refusal("an identity that does not exist", &["@ghost"][..]),
        Refusal {
            identity: Some(json!({ "name": "work", "agent": "codex" })),
            ..refusal("a Codex identity", &["@work"][..])
        },
        refusal(
            "a configuration profile that does not exist",
            &["@work", "--config-profile", "missing"][..],
        ),
        refusal(
            "a provider that does not exist",
            &["@work", "--provider", "missing"][..],
        ),
        Refusal {
            identity: Some(
                json!({ "name": "work", "credential": { "sources": [{ "env": "WORK_TOKEN_NOT_SET" }], "target": "oauthToken" } }),
            ),
            ..refusal("an identity credential with no token", &["@work"][..])
        },
        Refusal {
            env: Some(("ANTHROPIC_API_KEY", "placeholder")),
            ..refusal("an ambient credential", &["@work"][..])
        },
        Refusal {
            frontdoor: false,
            ..refusal(
                "a routed launch with no front door wired",
                &["@work", "--headroom"][..],
            )
        },
    ];
    for refused in refusals {
        let root = TempRoot::new("refused");
        let farm_fs = RealFarmFs::new();
        let id = seeded_work_identity(&root);
        if let Some(identity) = &refused.identity {
            std::fs::write(
                Path::new(&root.paths.identities_dir)
                    .join(&id)
                    .join("identity.json"),
                identity.to_string(),
            )
            .expect("write the identity");
        }
        let fake_bin = root.make_fake_binary("claude");
        let mut env = root.base_env();
        env.extend(
            refused
                .env
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let now = fixed_now(1_700_000_000_000.0);
        let farm = make_farm_runtime(&root, &farm_fs, &now, &no_sleep_f64);
        let resolve_bin = |_: Option<&str>| {
            Ok(DiscoveredClaudeBinary {
                path: fake_bin.clone(),
                source: VersionSource::Path,
                version: Some("2.1.335".to_owned()),
            })
        };
        let frontdoor = FakeFrontDoor::new(root.paths.frontdoor_ca_cert_file.clone());
        let argv: Vec<String> = refused.argv.iter().map(|arg| (*arg).to_owned()).collect();
        let error = prepare_launch(&PrepareLaunchParams {
            paths: &root.paths,
            fs: &RealConfigFs,
            env: &env,
            argv: &argv,
            is_pid_alive: &never_running,
            log: &RecordingLogPort::new(),
            resolve_claude_binary: &resolve_bin,
            picked_identity: None,
            directory_pinned_identity: None,
            directory_rule_config_profile: None,
            cli_flag_config_profile: None,
            global_default_config_profile: None,
            pools: None,
            farm: Some(&farm),
            names_lock: None,
            frontdoor: refused.frontdoor.then_some(&frontdoor as _),
            headroom: None,
            credentials: None,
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
        .expect_err(refused.name);
        assert_ne!(error.exit_code(), 0, "{}", refused.name);
        let left: Vec<String> = dir_entries(Path::new(&root.paths.root))
            .into_iter()
            .filter(|entry| entry.contains("identity-names"))
            .collect();
        assert_eq!(left, Vec::<String>::new(), "{}", refused.name);
        assert!(
            dir_entries(Path::new(&root.paths.launches_dir)).is_empty(),
            "{}",
            refused.name
        );
    }
}
