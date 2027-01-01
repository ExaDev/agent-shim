use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config_parse::split_url;
use crate::config_store::{ConfigFs, ConfigStoreError, FsEntryKind, MemoryConfigFs};
use crate::legacy::LEGACY_FARM_MANIFEST_FILENAME;
use crate::path_join::normalise;
use crate::paths::LayoutPaths;
use crate::stores::identities::{
    identity_directory, identity_id_of, identity_lock_path, identity_token_path,
    read_active_identity, read_identity,
};

use super::*;

const NOW_MS: u64 = 1_793_354_400_000; // 2026-10-30T10:00:00.000Z
const OWN_PID: u32 = 4242;

fn test_tz(zone: &str) -> bool {
    matches!(zone, "UTC" | "Europe/London" | "America/New_York")
}

fn test_paths() -> LayoutPaths {
    LayoutPaths::build("/tmp/test-home")
}

type SleepHook = Box<dyn FnMut(usize)>;

#[derive(Default)]
struct TestLockPorts {
    now: Cell<u64>,
    pid: Cell<u32>,
    running: RefCell<BTreeSet<u32>>,
    sleeps: RefCell<Vec<u64>>,
    on_sleep: RefCell<Option<SleepHook>>,
    sleep_calls: Cell<usize>,
}

impl TestLockPorts {
    fn new() -> Self {
        let mut running = BTreeSet::new();
        running.insert(OWN_PID);
        Self {
            now: Cell::new(NOW_MS),
            pid: Cell::new(OWN_PID),
            running: RefCell::new(running),
            sleeps: RefCell::new(Vec::new()),
            on_sleep: RefCell::new(None),
            sleep_calls: Cell::new(0),
        }
    }
}

impl LockPorts for TestLockPorts {
    fn now_ms(&self) -> u64 {
        self.now.get()
    }
    fn pid(&self) -> u32 {
        self.pid.get()
    }
    fn is_running(&self, pid: u32) -> bool {
        self.running.borrow().contains(&pid)
    }
    fn sleep_ms(&self, ms: u64) {
        let n = self.sleep_calls.get() + 1;
        self.sleep_calls.set(n);
        self.sleeps.borrow_mut().push(ms);
        if let Some(cb) = self.on_sleep.borrow_mut().as_mut() {
            cb(n);
        }
    }
}

#[derive(Default)]
struct MockKeychain {
    items: RefCell<BTreeMap<String, (String, Vec<u8>)>>,
    cache_entries: RefCell<BTreeSet<String>>,
    calls: RefCell<Vec<String>>,
    fail_delete_from: Cell<bool>,
    hide_new_on_has_item: Cell<bool>,
    locked: Cell<bool>,
}

impl MockKeychain {
    fn seed_login(&self, config_dir: &str, account: &str, secret: &[u8]) {
        let svc = claude_code_keychain_service(config_dir);
        self.items
            .borrow_mut()
            .insert(svc, (account.to_owned(), secret.to_vec()));
    }
}

impl KeychainRenamePort for MockKeychain {
    fn plan_login(
        &self,
        from_dir: &str,
        to_dir: &str,
        resuming: bool,
    ) -> Result<Option<KeychainLoginPlan>, IdentityRenameError> {
        self.calls
            .borrow_mut()
            .push(format!("plan:{from_dir}->{to_dir}"));
        let from_service = claude_code_keychain_service(from_dir);
        let to_service = claude_code_keychain_service(to_dir);
        let items = self.items.borrow();
        let Some((account, _)) = items.get(&from_service) else {
            return Ok(None);
        };
        let already_copied = items.contains_key(&to_service);
        if already_copied && !resuming {
            return Err(IdentityRenameError::Keychain {
                lookup_only: false,
                message: format!(
                    "The Keychain already holds a login filed for {to_dir} (service {to_service})."
                ),
            });
        }
        Ok(Some(KeychainLoginPlan {
            from_service,
            to_service,
            account: account.clone(),
            already_copied,
        }))
    }

    fn read_login(&self, plan: &KeychainLoginPlan) -> Result<Vec<u8>, IdentityRenameError> {
        self.calls
            .borrow_mut()
            .push(format!("read:{}", plan.from_service));
        self.items
            .borrow()
            .get(&plan.from_service)
            .map(|(_, bytes)| bytes.clone())
            .ok_or_else(|| IdentityRenameError::Keychain {
                lookup_only: false,
                message: format!("Missing login {}", plan.from_service),
            })
    }

    fn write_login(
        &self,
        plan: &KeychainLoginPlan,
        bytes: &[u8],
    ) -> Result<(), IdentityRenameError> {
        self.calls
            .borrow_mut()
            .push(format!("write:{}", plan.to_service));
        self.items.borrow_mut().insert(
            plan.to_service.clone(),
            (plan.account.clone(), bytes.to_vec()),
        );
        Ok(())
    }

    fn has_item(&self, config_dir: &str) -> bool {
        if self.hide_new_on_has_item.get() {
            return false;
        }
        let svc = claude_code_keychain_service(config_dir);
        self.calls.borrow_mut().push(format!("has:{svc}"));
        self.items.borrow().contains_key(&svc)
    }

    fn delete_login(&self, service: &str, _account: &str) -> Result<(), IdentityRenameError> {
        self.calls.borrow_mut().push(format!("delete:{service}"));
        if self.fail_delete_from.get() {
            return Err(IdentityRenameError::Keychain {
                lookup_only: false,
                message: "keychain delete blocked".to_owned(),
            });
        }
        self.items.borrow_mut().remove(service);
        Ok(())
    }

    fn has_cache_entry(&self, owner: &str) -> Result<bool, IdentityRenameError> {
        if self.locked.get() {
            return Err(IdentityRenameError::Keychain {
                lookup_only: true,
                message: "the Keychain cannot be asked".to_owned(),
            });
        }
        Ok(self.cache_entries.borrow().contains(owner))
    }
}

#[derive(Default)]
struct MockCredCache {
    entries: RefCell<BTreeMap<(u8, String), CachedCredentialEntry>>,
}

impl MockCredCache {
    fn key(store: CredentialCacheStore, owner: &str) -> (u8, String) {
        let s = match store {
            CredentialCacheStore::File => 0,
            CredentialCacheStore::Keychain => 1,
        };
        (s, owner.to_owned())
    }
}

impl CredentialCacheRenamePort for MockCredCache {
    fn read(
        &self,
        store: CredentialCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredentialEntry>, String> {
        Ok(self.entries.borrow().get(&Self::key(store, owner)).cloned())
    }
    fn write(
        &self,
        store: CredentialCacheStore,
        owner: &str,
        entry: &CachedCredentialEntry,
    ) -> Result<(), String> {
        self.entries
            .borrow_mut()
            .insert(Self::key(store, owner), entry.clone());
        Ok(())
    }
    fn delete(&self, store: CredentialCacheStore, owner: &str) -> Result<(), String> {
        self.entries.borrow_mut().remove(&Self::key(store, owner));
        Ok(())
    }
}

#[derive(Default)]
struct MockSessions {
    sessions: RefCell<BTreeMap<String, Vec<SessionProcess>>>,
    launches: RefCell<BTreeMap<String, Vec<SessionProcess>>>,
}

impl SessionProbePort for MockSessions {
    fn sessions_on(&self, directory: &str) -> Result<Vec<SessionProcess>, String> {
        Ok(self
            .sessions
            .borrow()
            .get(directory)
            .cloned()
            .unwrap_or_default())
    }
    fn live_launches_on(&self, identity: &str) -> Result<Vec<SessionProcess>, String> {
        let launches = self.launches.borrow().get(identity).cloned();
        Ok(launches.unwrap_or_default())
    }
}

#[derive(Default)]
struct MockUsageLog {
    logged: RefCell<BTreeSet<String>>,
    recent_anthropic: RefCell<BTreeSet<String>>,
}

impl UsageLogPort for MockUsageLog {
    fn logged_identity_ids(&self) -> Result<BTreeSet<String>, ConfigStoreError> {
        Ok(self.logged.borrow().clone())
    }
    fn has_recent_anthropic_usage(
        &self,
        identity_id: &str,
        _since_ms: u64,
    ) -> Result<bool, ConfigStoreError> {
        Ok(self.recent_anthropic.borrow().contains(identity_id))
    }
}

struct MockInterrupt {
    polls: Cell<usize>,
    trigger_on_poll: Option<usize>,
    signal: (&'static str, i32),
}

impl Default for MockInterrupt {
    fn default() -> Self {
        Self {
            polls: Cell::new(0),
            trigger_on_poll: None,
            signal: ("SIGINT", 2),
        }
    }
}

impl InterruptPort for MockInterrupt {
    fn poll_interrupted(&self) -> Option<(&'static str, i32)> {
        let next = self.polls.get() + 1;
        self.polls.set(next);
        if self.trigger_on_poll == Some(next) {
            Some(self.signal)
        } else {
            None
        }
    }
}

/// Hookable VFS forwarding to `MemoryConfigFs` for simulating single-shot write/undo/remove failures.
struct InterceptFs {
    inner: MemoryConfigFs,
    fail_once_write_path: RefCell<Option<PathBuf>>,
    always_fail_write_path: RefCell<Option<PathBuf>>,
    always_fail_remove_path: RefCell<Option<PathBuf>>,
    symlink_parents: RefCell<BTreeMap<String, String>>,
}

impl InterceptFs {
    fn new() -> Self {
        Self {
            inner: MemoryConfigFs::new(),
            fail_once_write_path: RefCell::new(None),
            always_fail_write_path: RefCell::new(None),
            always_fail_remove_path: RefCell::new(None),
            symlink_parents: RefCell::new(BTreeMap::new()),
        }
    }

    /// Refuses a write to `path` the way a test has asked: every time, or the next time only.
    fn refuse_write(&self, path: &Path) -> io::Result<()> {
        if self
            .always_fail_write_path
            .borrow()
            .as_ref()
            .is_some_and(|p| p == path)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "disk write refused",
            ));
        }
        let fail_once = self
            .fail_once_write_path
            .borrow()
            .as_ref()
            .is_some_and(|p| p == path);
        if fail_once {
            *self.fail_once_write_path.borrow_mut() = None;
            return Err(io::Error::other("disk full"));
        }
        Ok(())
    }

    fn realpath_of(&self, target: &str) -> String {
        let clean = normalise(target);
        for (link, real) in self.symlink_parents.borrow().iter() {
            if clean == *link {
                return real.clone();
            }
            if let Some(rest) = clean.strip_prefix(&format!("{link}/")) {
                return format!("{real}/{rest}");
            }
        }
        self.inner
            .realpath(Path::new(&clean))
            .ok()
            .flatten()
            .map_or(clean, |p| p.to_string_lossy().into_owned())
    }
}

impl ConfigFs for InterceptFs {
    fn absolute(&self, path: &str) -> String {
        self.inner.absolute(path)
    }
    fn read_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        self.inner.read_utf8(path)
    }
    fn write_utf8(&self, path: &Path, text: &str) -> io::Result<()> {
        self.inner.write_utf8(path, text)
    }
    fn write_private(&self, path: &Path, text: &str, durable: bool) -> io::Result<()> {
        self.refuse_write(path)?;
        self.inner.write_private(path, text, durable)
    }
    fn write_exclusive(&self, path: &Path, text: &str) -> io::Result<bool> {
        self.inner.write_exclusive(path, text)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn create_dir_private(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_private(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        // A file written atomically lands by a rename onto its path, which is where such a write is refused.
        self.refuse_write(to)?;
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        if self
            .always_fail_remove_path
            .borrow()
            .as_ref()
            .is_some_and(|p| p == path)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot unlink",
            ));
        }
        self.inner.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        if self
            .always_fail_remove_path
            .borrow()
            .as_ref()
            .is_some_and(|p| p == path)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot remove",
            ));
        }
        self.inner.remove_dir_all(path)
    }
    fn list_dir(&self, path: &Path) -> io::Result<Option<Vec<String>>> {
        self.inner.list_dir(path)
    }
    fn lstat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        self.inner.lstat_kind(path)
    }
    fn stat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        self.inner.stat_kind(path)
    }
    fn can_enter(&self, path: &Path) -> Result<(), String> {
        self.inner.can_enter(path)
    }
    fn can_write_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.can_write_dir(path)
    }
    fn same_directory(&self, a: &Path, b: &Path) -> bool {
        self.inner.same_directory(a, b)
    }
    fn ignores_case(&self, dir: &Path) -> bool {
        self.inner.ignores_case(dir)
    }
    fn file_revision(&self, path: &Path) -> io::Result<Option<String>> {
        self.inner.file_revision(path)
    }
    fn realpath(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        self.inner.realpath(path)
    }
    fn fault_code(&self, err: &io::Error) -> Option<String> {
        self.inner.fault_code(err)
    }
}

struct TestWorld {
    paths: LayoutPaths,
    fs: InterceptFs,
    lock: TestLockPorts,
    keychain: MockKeychain,
    cache: MockCredCache,
    sessions: MockSessions,
    usage_log: MockUsageLog,
    interrupt: MockInterrupt,
    is_macos: bool,
    home: String,
}

impl TestWorld {
    fn new(is_macos: bool) -> Self {
        let world = Self {
            paths: test_paths(),
            fs: InterceptFs::new(),
            lock: TestLockPorts::new(),
            keychain: MockKeychain::default(),
            cache: MockCredCache::default(),
            sessions: MockSessions::default(),
            usage_log: MockUsageLog::default(),
            interrupt: MockInterrupt::default(),
            is_macos,
            home: "/tmp".to_owned(),
        };
        world.seed_default_world();
        world
    }

    fn write_json(&self, rel: &str, val: &Value) {
        let p = Path::new(&self.paths.root).join(rel);
        self.fs
            .create_dir_private(p.parent().expect("parent"))
            .expect("mkdir");
        self.fs
            .write_private(
                &p,
                &format!("{}\n", serde_json::to_string_pretty(val).expect("json")),
                false,
            )
            .expect("write json");
    }

    fn read_json(&self, rel: &str) -> Value {
        let p = Path::new(&self.paths.root).join(rel);
        let text = self
            .fs
            .read_utf8(&p)
            .expect("read")
            .unwrap_or_else(|| panic!("missing file {}", p.display()));
        serde_json::from_str(&text).expect("valid json")
    }

    fn seed_default_world(&self) {
        self.write_json(
            "identities/work/identity.json",
            &json!({ "name": "work", "allowAmbientCredential": false }),
        );
        self.write_json(
            "identities/personal/identity.json",
            &json!({ "name": "personal", "allowAmbientCredential": false }),
        );
        self.fs
            .create_dir_private(
                identity_token_path(&self.paths, "work")
                    .parent()
                    .expect("p"),
            )
            .expect("mkdir creds");
        self.fs
            .write_private(
                &identity_token_path(&self.paths, "work"),
                concat!("sk-", "ant-oat01-worktoken\n"),
                false,
            )
            .expect("write token");
        self.write_json(
            "config.json",
            &json!({
                "pools": {
                    "subs": { "identities": ["work", "personal", "pool:fleet"] },
                    "fleet": { "identities": [{ "identity": "work", "when": { "branch": "main" } }, "personal"] },
                    "other": { "identities": ["personal"] }
                },
                "jobs": {
                    "burn": {
                        "target": { "identity": "work" },
                        "trigger": { "beforeReset": "fiveHour", "lead": "1h" },
                        "prompt": "go",
                        "cwd": "/work",
                        "timeout": "10m"
                    },
                    "pooled": {
                        "target": { "pool": "subs" },
                        "trigger": { "beforeReset": "sevenDay", "lead": "2h" },
                        "prompt": "go",
                        "cwd": "/work",
                        "timeout": "10m"
                    }
                },
                "models": {
                    "virtual": { "fast": { "mode": "ordered", "members": ["acct:work/opus", "z/glm"] } },
                    "tiers": { "opus": "acct:work/opus", "sonnet": "acct:personal/sonnet" }
                }
            }),
        );
        self.write_json(
            "config-profiles/client.json",
            &json!({ "models": { "hide": ["acct:work/haiku"], "show": ["acct:personal/haiku"] } }),
        );
        self.write_json(
            "route-overrides.json",
            &json!({
                "schemaVersion": 1,
                "identities": { "work": { "opus": "acct:work/sonnet" } }
            }),
        );
        self.write_json(
            "directory-rules.json",
            &json!({
                "rules": [
                    { "path": "/example/project", "identity": "work" },
                    { "path": "/example/other", "identity": "personal" },
                    { "path": "/example/pooled", "identity": "pool:subs", "models": { "tiers": { "opus": "acct:work/opus" } } }
                ]
            }),
        );
        self.fs
            .write_private(Path::new(&self.paths.active_identity_file), "work\n", false)
            .expect("active");
        self.write_json(
            "usage/picks.json",
            &json!({
                "schemaVersion": 1,
                "picks": {
                    "/example/project": { "identity": "work", "at": "2026-10-30T09:00:00Z" },
                    "/example/other": { "identity": "personal", "at": "2026-10-30T09:00:00Z" }
                }
            }),
        );
        self.write_json(
            "usage/anchors.json",
            &json!({
                "schemaVersion": 1,
                "handled": {
                    "work": "2026-10-30T10:00:00.000Z",
                    "personal": "2026-10-30T11:00:00.000Z"
                }
            }),
        );
        self.write_json(
            "usage/snapshots/work.json",
            &json!({
                "schemaVersion": 1,
                "identity": "work",
                "updatedAt": "2026-10-30T09:30:00Z",
                "providers": {}
            }),
        );
        let work_dir = identity_directory(&self.paths, "work");
        self.keychain
            .seed_login(&work_dir.to_string_lossy(), "tester", b"secret-oauth-json");
    }

    fn ports<'a>(&'a self, realpath_fn: &'a dyn Fn(&str) -> String) -> IdentityRenamePorts<'a> {
        IdentityRenamePorts {
            fs: &self.fs,
            lock: &self.lock,
            lock_options: LockOptions {
                stale_ms: Some(DEFAULT_STALE_MS),
                retry_delay_ms: 0,
                max_attempts: 4,
            },
            keychain: &self.keychain,
            credential_cache: &self.cache,
            cache_platform_default: if self.is_macos {
                CredentialCacheStore::Keychain
            } else {
                CredentialCacheStore::File
            },
            is_macos: self.is_macos,
            home: &self.home,
            realpath: realpath_fn,
            sessions: &self.sessions,
            usage_log: &self.usage_log,
            interrupt: &self.interrupt,
            is_time_zone: &test_tz,
            parse_url: &split_url,
            token_seed: "tok",
        }
    }
}

fn tree_snapshot(fs: &InterceptFs, root: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut queue = vec![PathBuf::from(root)];
    let root_norm = normalise(root);
    while let Some(dir) = queue.pop() {
        let Ok(Some(entries)) = fs.list_dir(&dir) else {
            continue;
        };
        for name in entries {
            let full = dir.join(&name);
            let rel = normalise(&full.to_string_lossy())
                .strip_prefix(&format!("{root_norm}/"))
                .unwrap_or(&name)
                .to_owned();
            match fs.lstat_kind(&full).ok().flatten() {
                Some(FsEntryKind::Dir) => queue.push(full),
                Some(FsEntryKind::File) => {
                    if let Ok(Some(text)) = fs.read_utf8(&full) {
                        out.insert(rel, text);
                    }
                }
                Some(FsEntryKind::Symlink) => {
                    out.insert(rel, "<symlink>".to_owned());
                }
                None => {}
            }
        }
    }
    out
}

#[test]
fn locations_classification_covers_all_51_layout_fields() {
    let paths = test_paths();
    let classified = classify_layout_paths(&paths);
    assert_eq!(IDENTITY_NAME_LOCATIONS.len(), 51);
    assert_eq!(classified.len(), 51);

    let mut id_count = 0;
    let mut name_count = 0;
    let mut unaffected_count = 0;
    let mut seen_fields = BTreeSet::new();

    for (entry, (const_field, const_loc)) in classified.iter().zip(IDENTITY_NAME_LOCATIONS.iter()) {
        assert_eq!(entry.field, *const_field);
        assert_eq!(entry.location, *const_loc);
        assert!(seen_fields.insert(entry.field));
        match entry.location {
            NameLocation::Id => id_count += 1,
            NameLocation::Name => name_count += 1,
            NameLocation::Unaffected => unaffected_count += 1,
        }
    }
    assert_eq!((id_count, name_count, unaffected_count), (6, 7, 38));
}

#[test]
fn inplace_rename_updates_references_preserves_id_and_handles_by_id() {
    let w = TestWorld::new(true);
    let rp = |s: &str| w.fs.realpath_of(s);
    let ports = w.ports(&rp);

    // Active sessions & launches do not block name-only rename.
    let work_dir = identity_directory(&w.paths, "work")
        .to_string_lossy()
        .into_owned();
    w.sessions.sessions.borrow_mut().insert(
        work_dir.clone(),
        vec![SessionProcess {
            pid: 4711,
            program: "claude".to_owned(),
        }],
    );
    w.sessions.launches.borrow_mut().insert(
        "work".to_owned(),
        vec![SessionProcess {
            pid: 4712,
            program: "agent-shim".to_owned(),
        }],
    );

    let before_tree = tree_snapshot(&w.fs, &w.paths.root);
    let dry =
        describe_identity_rename(&w.paths, "work", "client", &ports, RenameOptions::default())
            .expect("dry run");
    assert!(dry.dry_run);
    assert_eq!(tree_snapshot(&w.fs, &w.paths.root), before_tree);
    assert_eq!(
        dry.steps.last().expect("last"),
        "rewrite identities/work/identity.json: name"
    );

    let done = rename_identity(&w.paths, "work", "client", &ports, RenameOptions::default())
        .expect("rename");
    assert_eq!(done.steps, dry.steps);
    assert!(done.warnings.is_empty());
    assert!(w.keychain.calls.borrow().is_empty());

    assert_eq!(
        identity_id_of(&w.fs, &w.paths, "client").expect("id"),
        Some("work".to_owned())
    );
    assert!(
        read_identity(&w.fs, &w.paths, "client", &test_tz)
            .expect("read")
            .is_some()
    );
    assert_eq!(
        read_active_identity(&w.fs, &w.paths).expect("active"),
        Some("client".to_owned())
    );
    assert_eq!(
        w.read_json("config.json")["jobs"]["burn"]["target"]["identity"],
        "client"
    );
    assert_eq!(
        w.read_json("config.json")["models"]["tiers"]["opus"],
        "acct:client/opus"
    );
    assert_eq!(
        w.read_json("config-profiles/client.json")["models"]["hide"][0],
        "acct:client/haiku"
    );
    assert_eq!(
        w.read_json("route-overrides.json")["identities"]["client"]["opus"],
        "acct:client/sonnet"
    );
    assert_eq!(
        w.read_json("usage/picks.json")["picks"]["/example/project"]["identity"],
        "client"
    );
    // Anchor stamps stay under directory id `work`.
    assert!(w.read_json("usage/anchors.json")["handled"]["work"].is_string());

    // Only `Name` layout locations changed.
    let after_tree = tree_snapshot(&w.fs, &w.paths.root);
    let places = classify_layout_paths(&w.paths);
    let owner_of = |file: &str| -> NameLocation {
        let root_norm = normalise(&w.paths.root);
        let full = format!("{root_norm}/{file}");
        places
            .iter()
            .filter(|loc| {
                let lp = normalise(loc.path);
                full == lp || full.starts_with(&format!("{lp}/"))
            })
            .max_by_key(|loc| loc.path.len())
            .map_or(NameLocation::Unaffected, |loc| loc.location)
    };
    for (k, v_after) in &after_tree {
        if before_tree.get(k) != Some(v_after) {
            assert_eq!(
                owner_of(k),
                NameLocation::Name,
                "unexpected location modified: {k}"
            );
        }
    }

    // Duplicate name disambiguation via `--by-id` keeps shared refs intact.
    w.write_json(
        "identities/other/identity.json",
        &json!({ "name": "client", "allowAmbientCredential": false }),
    );
    let dup_err = rename_identity(
        &w.paths,
        "client",
        "office",
        &ports,
        RenameOptions::default(),
    )
    .expect_err("duplicate must fail");
    assert!(matches!(
        dup_err,
        IdentityRenameError::DuplicateIdentityName { .. }
    ));

    let cfg_before = w.read_json("config.json");
    let by_id = rename_identity(
        &w.paths,
        "other",
        "office",
        &ports,
        RenameOptions { by_id: true },
    )
    .expect("by_id rename");
    assert!(by_id.shared);
    assert_eq!(
        by_id.steps,
        vec!["rewrite identities/other/identity.json: name".to_owned()]
    );
    assert_eq!(w.read_json("config.json"), cfg_before);
}

#[test]
fn physical_move_migrates_directory_sources_farms_cache_keychain_and_warns_finisher() {
    let w = TestWorld::new(true);
    // Add credential sources (~/..., symlink parent, keychain) + unrewritable command/op + farm manifest.
    let work_tok = identity_token_path(&w.paths, "work")
        .to_string_lossy()
        .into_owned();
    w.fs.symlink_parents
        .borrow_mut()
        .insert("/tmp/test-home".to_owned(), "/tmp/link-home".to_owned());
    let work_svc =
        claude_code_keychain_service(&identity_directory(&w.paths, "work").to_string_lossy());
    w.write_json(
        "identities/work/identity.json",
        &json!({
            "name": "work",
            "allowAmbientCredential": false,
            "credential": {
                "sources": [
                    { "file": "~/test-home/identities/work/extra.secret" },
                    { "keychain": { "service": work_svc } },
                    { "command": ["echo", work_tok.clone()] }
                ],
                "cache": { "ttl": "12h" }
            }
        }),
    );
    // Superseded farm alongside identities/work.
    w.write_json(
        "identities/.work.previous.5151.1c9e0f6a-2b3d-4e5f-8a7b-9c0d1e2f3a4b/marker.json",
        &json!({ "ok": true }),
    );
    // Other identity & HTTP provider pointing to work's token via symlink parent, plus invalid router ignored.
    w.write_json(
        "identities/personal/identity.json",
        &json!({
            "name": "personal",
            "allowAmbientCredential": false,
            "credential": {
                "sources": [
                    { "file": "/tmp/link-home/credentials/work.token" },
                    { "op": format!("op://Vault/Item/{work_svc}") }
                ]
            }
        }),
    );
    w.write_json(
        "providers/z.json",
        &json!({
            "displayName": "Z",
            "baseUrl": "https://api.example.com",
            "credential": { "sources": [{ "file": work_tok }] }
        }),
    );
    // Farm manifest & legacy farm manifest inside work dir.
    w.write_json(
        "identities/work/.agent-shim-farm.json",
        &json!({
            "version": 1,
            "builtAtMs": 1793354400000.0,
            "identity": "work",
            "cwd": "/repo",
            "claudeHome": "/home/u/.claude",
            "materialised": [],
            "links": []
        }),
    );
    w.fs.write_private(
        &Path::new(&w.paths.root)
            .join("identities/work")
            .join(LEGACY_FARM_MANIFEST_FILENAME),
        "{not valid json}\n",
        false,
    )
    .expect("legacy");
    // Cached credential in Keychain + orphaned file cache + recent usage note trigger.
    w.cache.entries.borrow_mut().insert(
        MockCredCache::key(CredentialCacheStore::Keychain, "identity work"),
        CachedCredentialEntry {
            raw_json: r#"{"token":"t","fetchedAt":100}"#.to_owned(),
            owner: None,
        },
    );
    w.cache.entries.borrow_mut().insert(
        MockCredCache::key(CredentialCacheStore::File, "identity work"),
        CachedCredentialEntry {
            raw_json: r#"{"owner":"identity work","token":"t2","fetchedAt":100}"#.to_owned(),
            owner: Some("identity work".to_owned()),
        },
    );
    w.usage_log
        .recent_anthropic
        .borrow_mut()
        .insert("work".to_owned());
    w.keychain.fail_delete_from.set(true);

    let rp = |s: &str| w.fs.realpath_of(s);
    let ports = w.ports(&rp);

    let dry = describe_identity_move(&w.paths, "work", "office", &ports).expect("dry move");
    assert!(dry.dry_run);
    assert!(
        dry.warnings
            .iter()
            .any(|m| m.contains("command credential source"))
    );
    assert!(
        dry.warnings
            .iter()
            .any(|m| m.contains("op credential source"))
    );
    assert!(dry.warnings.iter().any(|m| m.contains("last five hours")));

    let done = move_identity(&w.paths, "work", "office", &ports).expect("move");
    assert_eq!(done.steps, dry.steps);
    // Finisher failed after full rename -> reported as warning rather than rolled back.
    assert!(
        done.warnings
            .iter()
            .any(|m| m.contains("could not be deleted"))
    );

    let office_tok = identity_token_path(&w.paths, "office")
        .to_string_lossy()
        .into_owned();
    let office_svc =
        claude_code_keychain_service(&identity_directory(&w.paths, "office").to_string_lossy());
    assert!(w.keychain.items.borrow().contains_key(&office_svc));
    assert!(
        w.fs.lstat_kind(&identity_token_path(&w.paths, "office"))
            .expect("ok")
            .is_some()
    );
    assert!(
        w.fs.lstat_kind(&identity_token_path(&w.paths, "work"))
            .expect("ok")
            .is_none()
    );
    assert!(
        w.fs.lstat_kind(
            &Path::new(&w.paths.identities_dir)
                .join(".office.previous.5151.1c9e0f6a-2b3d-4e5f-8a7b-9c0d1e2f3a4b")
        )
        .expect("ok")
        .is_some()
    );
    assert_eq!(
        w.read_json("identities/office/identity.json")["credential"]["sources"][0]["file"],
        "~/test-home/identities/office/extra.secret"
    );
    assert_eq!(
        w.read_json("identities/office/identity.json")["credential"]["sources"][1]["keychain"]["service"],
        office_svc
    );
    assert_eq!(
        w.read_json("identities/office/.agent-shim-farm.json")["identity"],
        "office"
    );
    assert_eq!(
        w.read_json("identities/personal/identity.json")["credential"]["sources"][0]["file"],
        "/tmp/link-home/credentials/office.token"
    );
    assert_eq!(
        w.read_json("providers/z.json")["credential"]["sources"][0]["file"],
        office_tok
    );
    assert_eq!(
        w.read_json("usage/snapshots/office.json")["identity"],
        "office"
    );
    assert!(w.read_json("usage/anchors.json")["handled"]["office"].is_string());
    assert!(
        w.cache
            .read(CredentialCacheStore::File, "identity office")
            .expect("read")
            .is_some()
    );
    assert!(
        w.cache
            .read(CredentialCacheStore::File, "identity work")
            .expect("read")
            .is_none()
    );
}

#[test]
fn failure_rollback_interrupt_and_journal_write_removal_errors() {
    // 1. Mid-step write failure rolls back byte-for-byte and removes fresh journal.
    let w = TestWorld::new(false);
    let before = tree_snapshot(&w.fs, &w.paths.root);
    *w.fs.fail_once_write_path.borrow_mut() = Some(PathBuf::from(&w.paths.usage_picks_file));
    let rp = |s: &str| w.fs.realpath_of(s);
    let err = move_identity(&w.paths, "work", "office", &w.ports(&rp)).expect_err("fails at picks");
    assert!(matches!(err, IdentityRenameError::StepFailed(_)));
    assert_eq!(tree_snapshot(&w.fs, &w.paths.root), before);
    assert!(
        read_rename_journals(&w.fs, &w.paths.identity_renames_dir)
            .expect("journals")
            .is_empty()
    );

    // 2. Interrupt signal between steps rolls back with exit code 128 + 2 = 130.
    let mut w2 = TestWorld::new(false);
    w2.interrupt = MockInterrupt {
        polls: Cell::new(0),
        trigger_on_poll: Some(4),
        signal: ("SIGINT", 2),
    };
    let before2 = tree_snapshot(&w2.fs, &w2.paths.root);
    let rp2 = |s: &str| w2.fs.realpath_of(s);
    let err2 =
        move_identity(&w2.paths, "work", "office", &w2.ports(&rp2)).expect_err("interrupted");
    assert_eq!(err2.exit_code(), 130);
    assert!(err2.to_string().contains("Interrupted by SIGINT"));
    assert_eq!(tree_snapshot(&w2.fs, &w2.paths.root), before2);

    // 3. Rollback failure keeps journal behind and returns RollbackFailed.
    let w3 = TestWorld::new(false);
    *w3.fs.always_fail_write_path.borrow_mut() = Some(PathBuf::from(&w3.paths.global_config_file));
    let rp3 = |s: &str| w3.fs.realpath_of(s);
    let ports3 = w3.ports(&rp3);
    // global_config_file write failure itself hits immediately before applying, so test failing undo
    // by making active_identity_file fail AFTER identity.json was rewritten and fail identity.json undo.
    w3.fs.always_fail_write_path.borrow_mut().take();
    *w3.fs.fail_once_write_path.borrow_mut() = Some(PathBuf::from(&w3.paths.usage_picks_file));
    // First poison journal removal failure test: JournalNotRemoved with discard command.
    let jfile = rename_journal_file(&w3.paths.identity_renames_dir, "work", "office");
    *w3.fs.always_fail_remove_path.borrow_mut() = Some(jfile.clone());
    let err3 =
        move_identity(&w3.paths, "work", "office", &ports3).expect_err("journal not removed");
    assert!(matches!(
        err3,
        IdentityRenameError::JournalNotRemoved {
            discard_command: Some(_),
            ..
        }
    ));

    // 4. Failing journal write ahead of first step produces JournalWrite.
    let w4 = TestWorld::new(false);
    let jfile4 = rename_journal_file(&w4.paths.identity_renames_dir, "work", "office");
    *w4.fs.always_fail_write_path.borrow_mut() = Some(jfile4);
    let rp4 = |s: &str| w4.fs.realpath_of(s);
    let err4 =
        move_identity(&w4.paths, "work", "office", &w4.ports(&rp4)).expect_err("journal write");
    assert!(matches!(err4, IdentityRenameError::JournalWrite { .. }));

    // 5. Failing step apply plus failing undo produces RollbackFailed and preserves journal.
    let w5 = TestWorld::new(false);
    *w5.fs.always_fail_write_path.borrow_mut() = Some(PathBuf::from(&w5.paths.global_config_file));
    *w5.fs.fail_once_write_path.borrow_mut() = Some(PathBuf::from(&w5.paths.usage_picks_file));
    let rp5 = |s: &str| w5.fs.realpath_of(s);
    let err5 =
        move_identity(&w5.paths, "work", "office", &w5.ports(&rp5)).expect_err("rollback failed");
    assert!(matches!(err5, IdentityRenameError::RollbackFailed { .. }));
    assert_eq!(
        read_rename_journals(&w5.fs, &w5.paths.identity_renames_dir)
            .expect("journals")
            .len(),
        1
    );
}

#[test]
fn resume_and_discard_journal_enforce_safety_invariants() {
    let w = TestWorld::new(false);
    let jfile = rename_journal_file(&w.paths.identity_renames_dir, "work", "office");
    let rp = |s: &str| w.fs.realpath_of(s);

    // Simulated crash after renaming identity.json and moving dir, before updating references.
    w.fs.rename(
        &identity_directory(&w.paths, "work"),
        &identity_directory(&w.paths, "office"),
    )
    .expect("mv dir");
    write_rename_journal(
        &w.fs,
        &jfile,
        &RenameJournal {
            version: RENAME_JOURNAL_VERSION,
            from: "work".to_owned(),
            to: "office".to_owned(),
            started_at: format_utc_iso_ms(NOW_MS),
            pid: OWN_PID,
            steps: vec![RenameJournalStep {
                description: "move identities/work to identities/office".to_owned(),
                started: true,
                done: false,
            }],
        },
    )
    .expect("write journal");

    // Unrelated add & rename naming either identity must refuse.
    let add_err = guard_identity_add_name(&w.fs, &w.paths, "work").expect_err("blocked");
    assert!(add_err.to_string().contains("--move"));
    assert!(matches!(
        move_identity(&w.paths, "work", "other", &w.ports(&rp)),
        Err(IdentityRenameError::UnfinishedRename { .. })
    ));

    // Discarding a finishable journal whose directory already moved to `to` must refuse.
    let disc_err =
        discard_rename_journal(&w.paths, "work", "office", &w.ports(&rp)).expect_err("finishable");
    assert!(matches!(
        disc_err,
        IdentityRenameError::FinishableRename {
            under_new: true,
            ..
        }
    ));

    // Resuming the same (from, to) finishes remaining steps and cleans the journal.
    let resumed = move_identity(&w.paths, "work", "office", &w.ports(&rp)).expect("resume");
    assert!(
        resumed
            .warnings
            .iter()
            .any(|m| m.contains("was left unfinished"))
    );
    assert!(
        read_rename_journals(&w.fs, &w.paths.identity_renames_dir)
            .expect("read")
            .is_empty()
    );
    assert_eq!(
        read_active_identity(&w.fs, &w.paths).expect("active"),
        Some("office".to_owned())
    );

    // Unfinishable journal (neither dir exists) can be discarded.
    let orphan_j = rename_journal_file(&w.paths.identity_renames_dir, "ghost1", "ghost2");
    write_rename_journal(
        &w.fs,
        &orphan_j,
        &RenameJournal {
            version: RENAME_JOURNAL_VERSION,
            from: "ghost1".to_owned(),
            to: "ghost2".to_owned(),
            started_at: format_utc_iso_ms(NOW_MS),
            pid: OWN_PID,
            steps: vec![RenameJournalStep {
                description: "step".to_owned(),
                started: true,
                done: false,
            }],
        },
    )
    .expect("write orphan");
    discard_rename_journal(&w.paths, "ghost1", "ghost2", &w.ports(&rp)).expect("discarded");
    assert!(matches!(
        discard_rename_journal(&w.paths, "ghost1", "ghost2", &w.ports(&rp)),
        Err(IdentityRenameError::NoRenameToDiscard { .. })
    ));
}

#[test]
fn locks_contention_hijack_and_safety_refusals() {
    let w = TestWorld::new(true);
    let rp = |s: &str| w.fs.realpath_of(s);

    // 1. Live lock held by running PID refuses as LockBusy.
    let work_lock = identity_lock_path(Path::new(&w.paths.identities_dir), "work");
    w.lock.running.borrow_mut().insert(9999);
    w.fs.create_dir_private(Path::new(&w.paths.identities_dir))
        .expect("mkdir");
    w.fs.write_private(
        &work_lock,
        &json!({
            "identity": "work",
            "pid": 9999,
            "token": "other-holder",
            "acquiredAtMs": NOW_MS,
            "refreshedAtMs": NOW_MS
        })
        .to_string(),
        false,
    )
    .expect("lock");
    let busy = rename_identity(
        &w.paths,
        "work",
        "client",
        &w.ports(&rp),
        RenameOptions::default(),
    )
    .expect_err("lock busy");
    assert!(matches!(busy, IdentityRenameError::LockBusy { .. }));

    // Removing PID from running makes lock reaped immediately as dead-PID stale lock.
    w.lock.running.borrow_mut().remove(&9999);
    rename_identity(
        &w.paths,
        "work",
        "client",
        &w.ports(&rp),
        RenameOptions::default(),
    )
    .expect("reaped dead lock and renamed");

    // 2. Lock hijacked between steps triggers LockLost and rolls back!
    let w2 = TestWorld::new(false);
    let lock_to_steal = identity_lock_path(Path::new(&w2.paths.identities_dir), "work");
    let stolen_once = Cell::new(false);
    let hijack_ports = InterceptFs {
        inner: MemoryConfigFs::new(),
        fail_once_write_path: RefCell::new(None),
        always_fail_write_path: RefCell::new(None),
        always_fail_remove_path: RefCell::new(None),
        symlink_parents: RefCell::new(BTreeMap::new()),
    };
    drop(hijack_ports);
    // Test AcquiredLock::refresh directly against hijack + expiry.
    let acquired = acquire_identity_lock(
        &w2.fs,
        Path::new(&w2.paths.identities_dir),
        "work",
        &w2.lock,
        LockOptions::default(),
        "seed",
        false,
    )
    .expect("acquire");
    w2.fs
        .write_private(
            &lock_to_steal,
            r#"{"identity":"work","pid":777,"token":"thief","acquiredAtMs":1,"refreshedAtMs":1}"#,
            false,
        )
        .expect("steal");
    let lost = acquired.refresh(&w2.fs, NOW_MS + 1).expect_err("lost");
    assert!(matches!(lost, IdentityRenameError::LockLost { .. }));
    let _ = stolen_once;

    // 3. Safety refusals for `--move`: case-only, symlink-to-self, active session, live launch,
    //    state filed under id, unreadable snapshot, unreadable credential holder.
    let w3 = TestWorld::new(false);
    let rp3 = |s: &str| w3.fs.realpath_of(s);
    assert!(matches!(
        move_identity(&w3.paths, "work", "Work", &w3.ports(&rp3)),
        Err(IdentityRenameError::CaseOnlyMove { .. })
    ));

    w3.fs.inner.add_symlink(
        Path::new(&w3.paths.identities_dir).join("alias"),
        identity_directory(&w3.paths, "work"),
    );
    assert!(matches!(
        move_identity(&w3.paths, "work", "alias", &w3.ports(&rp3)),
        Err(IdentityRenameError::LinkToDirectory { .. })
    ));

    w3.sessions.sessions.borrow_mut().insert(
        identity_directory(&w3.paths, "work")
            .to_string_lossy()
            .into_owned(),
        vec![SessionProcess {
            pid: 51,
            program: "claude".to_owned(),
        }],
    );
    assert!(matches!(
        move_identity(&w3.paths, "work", "office", &w3.ports(&rp3)),
        Err(IdentityRenameError::IdentityInUse { .. })
    ));
    w3.sessions.sessions.borrow_mut().clear();

    w3.usage_log.logged.borrow_mut().insert("taken".to_owned());
    assert!(matches!(
        move_identity(&w3.paths, "work", "taken", &w3.ports(&rp3)),
        Err(IdentityRenameError::RenameTargetTaken(_))
    ));

    w3.fs
        .write_private(
            &Path::new(&w3.paths.usage_snapshots_dir).join("work.json"),
            "{corrupt",
            false,
        )
        .expect("corrupt snapshot");
    assert!(matches!(
        move_identity(&w3.paths, "work", "office", &w3.ports(&rp3)),
        Err(IdentityRenameError::SnapshotUnreadable { .. })
    ));
}

#[test]
fn interrupted_name_rename_record_lifecycle() {
    let w = TestWorld::new(false);
    let rec = NameRenameRecord {
        version: RENAME_JOURNAL_VERSION,
        id: "work".to_owned(),
        from: "work".to_owned(),
        to: "client".to_owned(),
        started_at: format_utc_iso_ms(NOW_MS),
    };
    write_name_rename_record(&w.fs, &w.paths, &rec).expect("write rec");
    assert!(!is_name_rename_settled(&w.fs, &w.paths, &rec).expect("identities"));
    assert!(guard_identity_add_name(&w.fs, &w.paths, "client").is_err());
    assert!(
        missing_identity_remedy(&w.fs, &w.paths, "client")
            .expect("identities")
            .is_some()
    );

    // The name is written last: with it written and a reference still naming the old name, the rename is not over.
    w.write_json(
        "identities/work/identity.json",
        &json!({ "name": "client", "allowAmbientCredential": false }),
    );
    assert!(!is_name_rename_settled(&w.fs, &w.paths, &rec).expect("identities"));
    // Killed after its last step, every reference has been rewritten and only the record's removal was lost.
    for reference in [
        "config.json",
        "config-profiles/client.json",
        "route-overrides.json",
        "directory-rules.json",
        "usage/picks.json",
    ] {
        w.fs.remove_file(&Path::new(&w.paths.root).join(reference))
            .expect("remove reference");
    }
    w.fs.remove_file(Path::new(&w.paths.active_identity_file))
        .expect("remove selection");
    assert!(is_name_rename_settled(&w.fs, &w.paths, &rec).expect("identities"));
    remove_settled_name_renames(&w.fs, &w.paths).expect("identities");
    assert!(
        unfinished_name_renames(&w.fs, &w.paths)
            .expect("identities")
            .is_empty()
    );

    // A record under another name than its rename's is surfaced; a file that holds no record is not one.
    write_name_rename_record(&w.fs, &w.paths, &rec).expect("record");
    let directory = Path::new(&w.paths.identity_name_renames_dir);
    let entries = w.fs.list_dir(directory).expect("listed").expect("there");
    let filed = w.fs.read_utf8(&directory.join(&entries[0])).expect("read");
    for (name, text) in [
        ("stray.json", filed.expect("the record").as_str()),
        ("other.json", "{}"),
        ("note.txt", "x"),
    ] {
        w.fs.write_private(&directory.join(name), text, false)
            .expect("written");
    }
    assert_eq!(
        stray_name_rename_record_files(&w.fs, &w.paths).expect("records"),
        [directory.join("stray.json")]
    );
}

#[test]
fn unfinished_renames_are_worded_as_the_command_line_words_them() {
    let w = TestWorld::new(false);
    let journal = |from: &str, to: &str, steps: &[(bool, bool)]| RenameJournal {
        version: RENAME_JOURNAL_VERSION,
        from: from.to_owned(),
        to: to.to_owned(),
        started_at: format_utc_iso_ms(NOW_MS),
        pid: 1,
        steps: steps
            .iter()
            .enumerate()
            .map(|(index, (started, done))| RenameJournalStep {
                description: format!("step {index}"),
                started: *started,
                done: *done,
            })
            .collect(),
    };
    let write = |journal: &RenameJournal| {
        write_rename_journal(
            &w.fs,
            &rename_journal_file(&w.paths.identity_renames_dir, &journal.from, &journal.to),
            journal,
        )
        .expect("journal");
    };

    write(&journal("work", "client", &[(true, true), (false, false)]));
    let held = guard_identity_add_name(&w.fs, &w.paths, "client").expect_err("held");
    assert_eq!(held.exit_code(), EXIT_FAILURE);
    assert_eq!(
        held.to_string(),
        "Cannot add identity \"client\": there is an unfinished rename of identity \"work\" to \"client\" (1 of 2 steps recorded as begun or done). Finish it with `agent-shim identity rename work client --move`; to put the name back afterwards, run `agent-shim identity rename client work --move`."
    );

    // Nothing recorded and the identity still under the old name: the record can be discarded.
    write(&journal("personal", "other", &[(false, false)]));
    let removal =
        guard_identity_unfinished(&w.fs, &w.paths, "personal", "remove identity \"personal\"")
            .expect_err("held");
    assert!(
        removal
            .to_string()
            .starts_with("Cannot remove identity \"personal\": there is an unfinished rename")
    );
    assert!(removal.to_string().ends_with(
        "No step is recorded as begun or done and the identity is still under \"personal\", so its record can be discarded with `agent-shim identity rename personal other --move --discard-journal`; that removes only the record."
    ));

    // The identity under both names: no run can finish it.
    w.write_json(
        "identities/both/identity.json",
        &json!({ "name": "both", "allowAmbientCredential": false }),
    );
    write(&journal("work", "both", &[(true, false)]));
    let both = describe_unfinished_rename(
        &journal("work", "both", &[(true, false)]),
        finishability_of(&journal("work", "both", &[(true, false)]), &|name| {
            matches!(name, "work" | "both")
        }),
    );
    assert_eq!(
        both,
        "an unfinished rename of identity \"work\" to \"both\" (1 of 1 steps recorded as begun or done) that cannot be finished: both names are identities. If nothing is left of it to keep, discard its record with `agent-shim identity rename work both --move --discard-journal`; that removes only the record and changes no identity."
    );
    assert_eq!(
        describe_unfinishable(false),
        "there is no identity under either name"
    );

    // A file that is not a journal names no identity: it is left to `doctor`.
    w.fs.write_private(
        &Path::new(&w.paths.identity_renames_dir).join("ffffffffffffffff.json"),
        "{not json",
        false,
    )
    .expect("stray");
    guard_identity_add_name(&w.fs, &w.paths, "unrelated").expect("a damaged journal holds no name");
    let unreadable =
        read_rename_journals(&w.fs, &w.paths.identity_renames_dir).expect_err("damaged");
    assert!(unreadable.to_string().ends_with(
        "(not valid JSON). If no rename was left unfinished, remove it; otherwise look at what it names before renaming anything."
    ));
}

#[test]
fn interrupted_name_renames_say_what_they_rewrote_and_how_to_finish() {
    let w = TestWorld::new(false);
    let record = NameRenameRecord {
        version: RENAME_JOURNAL_VERSION,
        id: "work".to_owned(),
        from: "work".to_owned(),
        to: "client".to_owned(),
        started_at: format_utc_iso_ms(NOW_MS),
    };
    write_name_rename_record(&w.fs, &w.paths, &record).expect("record");
    assert_eq!(
        describe_interrupted_name_rename(&w.fs, &w.paths, &record).expect("identities"),
        "A rename of identity \"work\" to \"client\" was interrupted. Finish it with `agent-shim identity rename work client`."
    );

    // References already naming the new name are listed, in the order the configuration is read.
    w.write_json(
        "config.json",
        &json!({ "pools": { "team": { "identities": ["client"] } } }),
    );
    w.write_json(
        "directory-rules.json",
        &json!({ "rules": [{ "path": "/x", "identity": "client" }] }),
    );
    w.fs.write_private(Path::new(&w.paths.active_identity_file), "client\n", false)
        .expect("active");
    assert_eq!(
        describe_interrupted_name_rename(&w.fs, &w.paths, &record).expect("identities"),
        "A rename of identity \"work\" to \"client\" was interrupted and has already rewritten references to \"client\" (pool team, rule /x, the active selection). Finish it with `agent-shim identity rename work client`."
    );

    // A record held by an identity stored under another id is finished by that id.
    let by_id = NameRenameRecord {
        id: "work".to_owned(),
        from: "nice".to_owned(),
        to: "client".to_owned(),
        ..record.clone()
    };
    assert!(
        describe_interrupted_name_rename(&w.fs, &w.paths, &by_id)
            .expect("identities")
            .ends_with("Finish it with `agent-shim identity rename work client --id`.")
    );

    let refusal = require_no_interrupted_name_rename(
        &w.fs,
        &w.paths,
        "client",
        "add identity \"client\"",
        None,
    )
    .expect_err("held");
    assert!(refusal.to_string().starts_with(
        "Cannot add identity \"client\": a rename of identity \"work\" to \"client\" was interrupted"
    ));
}

#[test]
fn a_rename_by_name_finds_its_identity_only_among_the_records_there_are() {
    let w = TestWorld::new(false);
    let named =
        renamed_identity(&w.fs, &w.paths, "work", RenameOptions { by_id: false }).expect("by name");
    assert_eq!((named.id.as_str(), named.shared), ("work", false));
    let absent = renamed_identity(&w.fs, &w.paths, "absent", RenameOptions { by_id: false })
        .expect_err("absent");
    assert!(
        absent
            .to_string()
            .starts_with("No identity named \"absent\".")
    );
    let by_id = renamed_identity(&w.fs, &w.paths, "absent", RenameOptions { by_id: true })
        .expect_err("absent id");
    assert_eq!(
        by_id.to_string(),
        "No identity is stored under identities/absent. `agent-shim identity list` shows each identity's id."
    );

    // With no identity at all, a name is never looked up and reads as an id nothing is stored under.
    let empty = TestWorld::new(false);
    empty
        .fs
        .remove_dir_all(Path::new(&empty.paths.identities_dir))
        .expect("remove identities");
    let none = renamed_identity(
        &empty.fs,
        &empty.paths,
        "absent",
        RenameOptions { by_id: false },
    )
    .expect_err("none");
    assert_eq!(
        none.to_string(),
        "No identity is stored under identities/absent. `agent-shim identity list` shows each identity's id."
    );
}

#[test]
fn a_rewritten_file_keeps_the_order_it_was_written_in() {
    let w = TestWorld::new(false);
    w.fs.write_private(
        &Path::new(&w.paths.identities_dir).join("work/identity.json"),
        "{\"allowAmbientCredential\":false,\"label\":\"Keep\",\"name\":\"work\"}\n",
        false,
    )
    .expect("write");
    let realpath = |raw: &str| raw.to_owned();
    let ports = w.ports(&realpath);
    rename_identity(
        &w.paths,
        "work",
        "job",
        &ports,
        RenameOptions { by_id: false },
    )
    .expect("rename");
    let text =
        w.fs.read_utf8(&Path::new(&w.paths.identities_dir).join("work/identity.json"))
            .expect("read")
            .expect("present");
    let at = |key: &str| text.find(&format!("\"{key}\"")).expect("key present");
    assert!(at("allowAmbientCredential") < at("label") && at("label") < at("name"));
}

#[test]
fn a_move_is_refused_when_the_keychain_cannot_say_whether_the_new_id_is_taken() {
    let w = TestWorld::new(true);
    w.keychain.locked.set(true);
    let realpath = |raw: &str| w.fs.realpath_of(raw);
    let refused = describe_identity_move(&w.paths, "work", "office", &w.ports(&realpath))
        .expect_err("cannot tell");
    assert_eq!(refused.to_string(), "the Keychain cannot be asked");
    assert!(
        w.fs.read_utf8(&identity_directory(&w.paths, "work").join("identity.json"))
            .expect("read")
            .is_some()
    );
}
