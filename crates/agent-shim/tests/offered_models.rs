//! Which `(provider, model)` pairs the defined providers offer, and what a file that cannot be read does to that list.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim::launcher::provider::{offered_models, offered_target_refs};
use agent_shim_core::launcher_core::catalogue::{
    catalogue_cache_path, catalogue_settings_fingerprint, catalogue_settings_path,
    catalogue_settings_text,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::keepers::catalogue_credential_fingerprint;
use agent_shim_door::provider_route::LocalStateFault;
use agent_shim_door::state::{
    DoorFs, FileFingerprint, FrontDoorState, RealDoorFs, write_front_door_codex_home,
    write_front_door_state,
};
use serde_json::{Value, json};

const GENERATION: &str = "10000000-0000-4000-8000-000000000001";
/// Above the highest process id any supported system gives.
const NO_PROCESS: u32 = 2_147_483_647;
const EMFILE: i32 = 24;
const EACCES: i32 = 13;

/// The real files, with reads of one path refused with one error number.
#[derive(Default)]
struct Failing(Option<(PathBuf, i32)>);

impl Failing {
    fn check(&self, path: &Path) -> io::Result<()> {
        match &self.0 {
            Some((failing, code)) if failing == path => Err(io::Error::from_raw_os_error(*code)),
            _ => Ok(()),
        }
    }
}

impl DoorFs for Failing {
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
        RealDoorFs.remove_recursive(path)
    }
    fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
        RealDoorFs.lstat_fingerprint(path)
    }
    fn revision(&self, path: &Path) -> io::Result<Option<String>> {
        RealDoorFs.revision(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        RealDoorFs.is_dir(path)
    }
}

struct World {
    root: PathBuf,
    paths: LayoutPaths,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl World {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("as-offered-{}-{next}", std::process::id()));
        let paths = LayoutPaths::build(&root.join("state").to_string_lossy());
        Self { root, paths }
    }

    fn write(file: impl AsRef<Path>, text: &str) {
        let file = file.as_ref();
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        std::fs::write(file, text).expect("a file");
    }

    fn define(&self, name: &str, provider: &Value) -> PathBuf {
        let file = Path::new(&self.paths.providers_dir).join(format!("{name}.json"));
        Self::write(&file, &provider.to_string());
        file
    }

    fn list_file(&self, name: &str) -> PathBuf {
        PathBuf::from(catalogue_cache_path(&self.paths.catalogue_dir, name, None))
    }

    /// Stores the list `<name>-served` as one fetched under `provider`.
    fn store(&self, name: &str, provider: &Value) {
        let list = json!({ "fetchedAt": 1, "url": "https://example.test/v1/models", "models": [{ "id": format!("{name}-served") }] });
        Self::write(self.list_file(name), &list.to_string());
        let digest = catalogue_settings_text(&catalogue_settings_fingerprint(provider), 1.0);
        Self::write(
            catalogue_settings_path(&self.paths.catalogue_dir, name),
            &digest,
        );
    }

    /// Stores a Codex list fetched for the login `token`, by `supervisor`.
    fn store_codex(file: &Path, token: &str, supervisor: Option<u32>) {
        let account = catalogue_credential_fingerprint(true, token, Some("workspace"));
        let mut list = json!({ "fetchedAt": 1, "url": "https://example.test", "models": [{ "id": "gpt" }], "credentialFingerprint": account });
        if let Some(supervisor) = supervisor {
            list["supervisorPid"] = json!(supervisor);
        }
        Self::write(file, &list.to_string());
    }

    fn login(&self, home: &str, token: &str) {
        let login = json!({ "tokens": { "access_token": token, "account_id": "workspace" } });
        Self::write(self.root.join(home).join("auth.json"), &login.to_string());
    }

    fn serving(&self, pid: u32) {
        let state = FrontDoorState {
            supervisor_pid: Some(pid),
            port: Some(1234),
            ..FrontDoorState::default()
        };
        let file = Path::new(&self.paths.frontdoor_state_file);
        write_front_door_state(&RealDoorFs, file, &state).expect("a state");
    }

    /// Records this process as the serving door, its Codex login under `home`, and answers the file it keeps `c`'s list in.
    fn serve(&self, home: &str) -> PathBuf {
        let pid = std::process::id();
        self.serving(pid);
        let home = self.root.join(home);
        let dir = Path::new(&self.paths.frontdoor_dir);
        write_front_door_codex_home(&RealDoorFs, dir, pid, &home.to_string_lossy(), GENERATION)
            .expect("a door record");
        let file = catalogue_cache_path(&self.paths.catalogue_dir, "c", Some((pid, GENERATION)));
        PathBuf::from(file)
    }

    fn read(&self, fs: Failing) -> Result<Vec<String>, LocalStateFault> {
        let home = self.root.join("launch").to_string_lossy().into_owned();
        let env = BTreeMap::from([("CODEX_HOME".to_owned(), home)]);
        offered_target_refs(
            Arc::new(fs),
            &self.paths,
            &env,
            &self.root.to_string_lossy(),
        )
    }

    fn offered(&self) -> Vec<String> {
        self.read(Failing::default()).expect("the offered models")
    }
}

fn http(base_url: &str) -> Value {
    json!({ "displayName": "H", "baseUrl": base_url, "credential": { "sources": [{ "literal": "unused" }] }, "catalogue": { "tier": "sonnet" } })
}

fn codex() -> Value {
    json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "literal": "unused" }] } })
}

#[test]
fn an_http_list_is_offered_only_while_it_was_fetched_under_the_providers_settings() {
    let world = World::new();
    world.define("h", &http("https://new.example"));
    world.store("h", &http("https://old.example"));
    assert!(world.offered().is_empty());
    world.store("h", &http("https://new.example"));
    assert_eq!(world.offered(), ["h/h-served"]);
}

#[test]
fn a_codex_list_is_offered_only_for_the_login_and_the_door_it_was_fetched_for() {
    let world = World::new();
    world.define("c", &codex());
    world.login("launch", "launch-account");
    World::store_codex(&world.list_file("c"), "another-account", None);
    assert!(world.offered().is_empty());
    World::store_codex(&world.list_file("c"), "launch-account", None);
    assert_eq!(world.offered(), ["c/gpt"]);
    // A recorded door that has exited serves nobody, so the launch's own login still decides.
    world.serving(NO_PROCESS);
    assert_eq!(world.offered(), ["c/gpt"]);

    world.login("door", "door-account");
    let list = world.serve("door");
    World::store_codex(&list, "door-account", Some(std::process::id()));
    assert_eq!(world.offered(), ["c/gpt"]);
    for other in [Some(std::process::id() + 1), None] {
        World::store_codex(&list, "door-account", other);
        assert!(world.offered().is_empty());
    }
}

#[test]
fn a_file_with_a_fault_of_its_own_offers_nothing_and_leaves_the_others() {
    let world = World::new();
    for name in ["bad", "good"] {
        world.define(name, &http("https://example.test"));
        world.store(name, &http("https://example.test"));
    }
    let digest = PathBuf::from(catalogue_settings_path(&world.paths.catalogue_dir, "bad"));
    for file in [world.list_file("bad"), digest] {
        let offered = world.read(Failing(Some((file, EACCES))));
        assert_eq!(offered.expect("the offered models"), ["good/good-served"]);
    }
}

#[test]
fn a_read_that_fails_for_the_moment_is_passed_on_and_never_read_as_nothing_offered() {
    let world = World::new();
    let provider = world.define("h", &http("https://example.test"));
    world.store("h", &http("https://example.test"));
    world.define("c", &codex());
    world.login("door", "door-account");
    let list = world.serve("door");
    World::store_codex(&list, "door-account", Some(std::process::id()));
    let record = format!("codex-homes/{}.json", std::process::id());
    for file in [
        world.list_file("h"),
        PathBuf::from(catalogue_settings_path(&world.paths.catalogue_dir, "h")),
        provider,
        PathBuf::from(&world.paths.providers_dir),
        PathBuf::from(&world.paths.frontdoor_state_file),
        Path::new(&world.paths.frontdoor_dir).join(record),
        world.root.join("door/auth.json"),
        list,
    ] {
        let fs = Arc::new(Failing(Some((file.clone(), EMFILE))));
        let read = offered_models(fs, &world.paths, &BTreeMap::new(), "/nowhere");
        let moment = matches!(&read, Err(LocalStateFault::Transient(code)) if code == "EMFILE");
        assert!(moment, "{}: {read:?}", file.display());
    }
    assert_eq!(world.offered(), ["c/gpt", "h/h-served"]);
}
