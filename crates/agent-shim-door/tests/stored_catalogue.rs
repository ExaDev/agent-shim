//! What the door reads of the model lists it stored, and of the refreshes that failed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::launcher_core::catalogue::{
    catalogue_settings_fingerprint, catalogue_settings_text,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::keepers::{
    CatalogueFailureMeta, CatalogueFailureRecord, CatalogueOwner, CatalogueRunStatus,
    PublishStatusFn, catalogue_status_publisher, providers_with_redirected_catalogue,
    read_catalogue_failure, read_catalogue_status, write_catalogue_status,
};
use agent_shim_door::provider_route::CachingCatalogueModels;
use agent_shim_door::state::{DoorFs, FileFingerprint, RealDoorFs};
use serde_json::{Value, json};

const DOOR: u32 = 4242;
const GENERATION: &str = "10000000-0000-4000-8000-000000000001";
const OTHER_GENERATION: &str = "10000000-0000-4000-8000-000000000002";
const LIST: &str = "/catalogue/spark.json";
const DIGEST: &str = "/catalogue/settings/spark.json";

/// Two files in memory whose revisions the test sets, counting the reads of the model list.
#[derive(Default)]
struct Stored {
    texts: Mutex<BTreeMap<PathBuf, String>>,
    revisions: Mutex<BTreeMap<PathBuf, String>>,
    after_list: Mutex<Option<(&'static str, &'static str)>>,
    reads: AtomicUsize,
}

impl Stored {
    fn put(&self, file: &str, text: &str, revision: Option<&str>) {
        self.texts
            .lock()
            .unwrap()
            .insert(file.into(), text.to_owned());
        let mut revisions = self.revisions.lock().unwrap();
        match revision {
            Some(revision) => revisions.insert(file.into(), revision.to_owned()),
            None => revisions.remove(Path::new(file)),
        };
    }
    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl DoorFs for Stored {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        let text = self.texts.lock().unwrap().get(path).cloned();
        if path == Path::new(LIST) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if let Some((file, revision)) = self.after_list.lock().unwrap().take() {
                self.revisions
                    .lock()
                    .unwrap()
                    .insert(file.into(), revision.to_owned());
            }
        }
        Ok(text)
    }
    fn revision(&self, path: &Path) -> io::Result<Option<String>> {
        Ok(self.revisions.lock().unwrap().get(path).cloned())
    }
    fn write_file_private(&self, _: &Path, _: &str) -> io::Result<()> {
        unreachable!("a lookup writes nothing")
    }
    fn write_file_exclusive(&self, _: &Path, _: &str) -> io::Result<bool> {
        unreachable!("a lookup writes nothing")
    }
    fn mkdirp(&self, _: &Path) -> io::Result<()> {
        unreachable!("a lookup writes nothing")
    }
    fn mkdir_private(&self, _: &Path) -> io::Result<()> {
        unreachable!("a lookup writes nothing")
    }
    fn remove_recursive(&self, _: &Path) -> io::Result<()> {
        unreachable!("a lookup writes nothing")
    }
    fn readdir(&self, _: &Path) -> io::Result<Vec<String>> {
        unreachable!("a lookup names its files")
    }
    fn lstat_fingerprint(&self, _: &Path) -> io::Result<Option<FileFingerprint>> {
        unreachable!("a lookup asks for revisions")
    }
    fn is_dir(&self, _: &Path) -> bool {
        unreachable!("a lookup names its files")
    }
}

fn provider_with(catalogue: &Value) -> Value {
    json!({
        "baseUrl": "https://x.example",
        "credential": { "sources": [{ "env": "SPARK_KEY" }] },
        "catalogue": catalogue,
    })
}

fn list_of(ids: &[&str]) -> String {
    let models: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
    json!({ "fetchedAt": 1, "url": "https://x.example/v1/models", "models": models }).to_string()
}

fn digest_of(provider: &Value) -> String {
    catalogue_settings_text(&catalogue_settings_fingerprint(provider), 1.0)
}

struct Lookup {
    files: Arc<Stored>,
    models: CachingCatalogueModels,
    provider: Value,
}

impl Lookup {
    fn new() -> Self {
        let files = Arc::new(Stored::default());
        let provider = provider_with(&json!({ "tier": "sonnet" }));
        files.put(LIST, &list_of(&["keep", "skip-me"]), Some("r1"));
        files.put(DIGEST, &digest_of(&provider), Some("s1"));
        let models = CachingCatalogueModels::new(
            Arc::clone(&files) as Arc<dyn DoorFs>,
            PathBuf::from("/catalogue"),
        );
        Self {
            files,
            models,
            provider,
        }
    }
    fn ids_for(&self, provider: &Value) -> Vec<String> {
        let models = self.models.read_models("spark", provider).unwrap();
        models.into_iter().map(|model| model.id).collect()
    }
    fn ids(&self) -> Vec<String> {
        self.ids_for(&self.provider)
    }
}

#[test]
fn one_parse_of_a_stored_list_serves_every_lookup_until_a_file_changes() {
    let lookup = Lookup::new();
    for _ in 0..4 {
        assert_eq!(lookup.ids(), ["keep", "skip-me"]);
    }
    let excluding = provider_with(&json!({ "tier": "sonnet", "exclude": ["skip-*"] }));
    assert_eq!(lookup.ids_for(&excluding), ["keep"]);
    let mut moved = lookup.provider.clone();
    moved["baseUrl"] = json!("https://moved.example");
    assert!(lookup.ids_for(&moved).is_empty());
    assert_eq!(lookup.files.reads(), 1);

    lookup.files.put(LIST, &list_of(&["new"]), Some("r2"));
    for _ in 0..4 {
        assert_eq!(lookup.ids(), ["new"]);
    }
    assert_eq!(lookup.files.reads(), 2);

    lookup.files.put(DIGEST, &digest_of(&moved), Some("s2"));
    for _ in 0..4 {
        assert!(lookup.ids().is_empty());
    }
    assert_eq!(lookup.ids_for(&moved), ["new"]);
    assert_eq!(lookup.files.reads(), 3);

    lookup.files.put(LIST, "{ not json", Some("r3"));
    for _ in 0..4 {
        assert!(lookup.ids_for(&moved).is_empty());
    }
    assert_eq!(lookup.files.reads(), 4);
}

#[test]
fn a_list_whose_files_have_no_revision_or_changed_while_read_is_read_again() {
    for file in [LIST, DIGEST] {
        let lookup = Lookup::new();
        lookup
            .files
            .revisions
            .lock()
            .unwrap()
            .remove(Path::new(file));
        for _ in 0..3 {
            assert_eq!(lookup.ids(), ["keep", "skip-me"]);
        }
        assert_eq!(lookup.files.reads(), 3, "{file} has no revision");

        let lookup = Lookup::new();
        *lookup.files.after_list.lock().unwrap() = Some((file, "while read"));
        for _ in 0..3 {
            assert_eq!(lookup.ids(), ["keep", "skip-me"]);
        }
        assert_eq!(
            lookup.files.reads(),
            2,
            "{file} changed during the first read"
        );
    }
}

#[test]
fn nothing_is_listed_without_an_opt_in_a_stored_list_or_the_digest_of_it() {
    let lookup = Lookup::new();
    let mut plain = lookup.provider.clone();
    plain.as_object_mut().unwrap().remove("catalogue");
    assert!(lookup.ids_for(&plain).is_empty());
    assert_eq!(lookup.files.reads(), 0);
    assert!(
        lookup
            .models
            .read_models("other", &lookup.provider)
            .unwrap()
            .is_empty()
    );

    let settings = catalogue_settings_fingerprint(&lookup.provider);
    for digest in [
        "{ not json".to_owned(),
        catalogue_settings_text(&settings, 2.0),
        json!({ "settings": settings }).to_string(),
    ] {
        let lookup = Lookup::new();
        lookup.files.put(DIGEST, &digest, Some("s2"));
        assert!(lookup.ids().is_empty(), "{digest}");
    }
    lookup.files.texts.lock().unwrap().remove(Path::new(DIGEST));
    assert!(lookup.ids().is_empty());
}

/// The files of a door that serves, or does not, in a directory of its own.
struct Door {
    paths: LayoutPaths,
    root: PathBuf,
}

impl Drop for Door {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Door {
    fn new(serving: bool, generation: bool) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let next = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("as-failures-{}-{next}", std::process::id()));
        let paths = LayoutPaths::build(&root.to_string_lossy());
        let homes = Path::new(&paths.frontdoor_dir).join("codex-homes");
        std::fs::create_dir_all(&homes).unwrap();
        if serving {
            let state = json!({ "port": 1234, "supervisorPid": DOOR }).to_string();
            std::fs::write(&paths.frontdoor_state_file, state).unwrap();
        }
        if generation {
            let record = json!({ "codexHome": "/home/testuser/.codex", "generation": GENERATION });
            std::fs::write(homes.join(format!("{DOOR}.json")), record.to_string()).unwrap();
        }
        Self { paths, root }
    }
    fn publisher(&self, generation: &str) -> PublishStatusFn {
        catalogue_status_publisher(
            Arc::new(RealDoorFs),
            self.paths.clone(),
            owner(generation),
            Arc::new(|| 7.0),
        )
    }
    fn fail(&self, generation: &str, name: &str, reason: &str, redirected: bool) {
        let settings = Some("settings-v1".to_owned());
        let failure = CatalogueFailureMeta {
            redirected,
            settings,
        };
        let publish = self.publisher(generation);
        publish(
            name,
            CatalogueRunStatus::Failed,
            None,
            Some(reason),
            &failure,
        )
        .unwrap();
    }
    fn failure(&self, name: &str) -> Option<CatalogueFailureRecord> {
        read_catalogue_failure(Arc::new(RealDoorFs), &self.paths, &owner(GENERATION), name)
    }
    fn redirected(&self, settings: Option<&str>) -> Vec<String> {
        let current = ["spark", "other", "fine", "unrecorded"]
            .map(|name| (name.to_owned(), settings.map(str::to_owned)));
        let found = providers_with_redirected_catalogue(
            Arc::new(RealDoorFs),
            &self.paths,
            &BTreeMap::from(current),
        );
        found.into_keys().collect()
    }
}

fn owner(generation: &str) -> CatalogueOwner {
    CatalogueOwner {
        pid: DOOR,
        generation: generation.to_owned(),
    }
}

#[test]
fn a_provider_is_named_for_a_redirect_its_serving_door_recorded_under_its_current_settings() {
    let door = Door::new(true, true);
    door.fail(
        GENERATION,
        "spark",
        "status 308, a redirect, which is not followed",
        true,
    );
    door.fail(
        GENERATION,
        "other",
        "a redirect, which is not followed",
        false,
    );
    let publish = door.publisher(GENERATION);
    let none = CatalogueFailureMeta::default();
    publish("fine", CatalogueRunStatus::Ready, None, None, &none).unwrap();
    assert_eq!(door.redirected(Some("settings-v1")), ["spark"]);
    assert!(door.redirected(Some("settings-v2")).is_empty());
    assert!(door.redirected(None).is_empty());

    let ready = CatalogueRunStatus::Ready;
    write_catalogue_status(
        &RealDoorFs,
        &door.paths,
        &owner(GENERATION),
        "spark",
        ready,
        None,
        Some(8.0),
    )
    .unwrap();
    assert!(
        door.failure("spark").is_some(),
        "the failure is left beside the newer status"
    );
    assert!(door.redirected(Some("settings-v1")).is_empty());

    door.fail(GENERATION, "spark", &"p".repeat(1200), true);
    assert_eq!(door.failure("spark").unwrap().reason, "p".repeat(600));
    assert_eq!(door.redirected(Some("settings-v1")), ["spark"]);
}

#[test]
fn no_provider_is_named_for_a_door_that_does_not_serve_or_another_generation() {
    for (serving, generation) in [(false, true), (true, false)] {
        let door = Door::new(serving, generation);
        door.fail(GENERATION, "spark", "status 308", true);
        assert!(door.redirected(Some("settings-v1")).is_empty());
    }
    let door = Door::new(true, true);
    door.fail(OTHER_GENERATION, "spark", "status 308", true);
    assert!(door.redirected(Some("settings-v1")).is_empty());
}

#[test]
fn a_failures_reason_lasts_until_the_provider_runs_or_refreshes_again() {
    let door = Door::new(true, true);
    let publish = door.publisher(GENERATION);
    let redirect = CatalogueFailureMeta {
        redirected: true,
        settings: Some("s".to_owned()),
    };
    let none = CatalogueFailureMeta::default();
    for after in [CatalogueRunStatus::Running, CatalogueRunStatus::Ready] {
        publish(
            "spark",
            CatalogueRunStatus::Failed,
            None,
            Some("status 308"),
            &redirect,
        )
        .unwrap();
        let recorded = door.failure("spark").unwrap();
        assert_eq!(
            (recorded.reason.as_str(), recorded.redirected),
            ("status 308", true)
        );
        publish(
            "spark",
            CatalogueRunStatus::Failed,
            None,
            Some("status 500"),
            &none,
        )
        .unwrap();
        let recorded = door.failure("spark").unwrap();
        assert_eq!(
            (recorded.reason.as_str(), recorded.redirected),
            ("status 500", false)
        );
        assert_eq!(recorded.settings, None);
        let status = read_catalogue_status(
            Arc::new(RealDoorFs),
            &door.paths,
            &owner(GENERATION),
            "spark",
        )
        .unwrap();
        assert_eq!(
            (status.status, status.recorded_at),
            (CatalogueRunStatus::Failed, Some(7.0))
        );
        publish("spark", after, None, Some("not a failure"), &redirect).unwrap();
        assert!(door.failure("spark").is_none());
    }
}

#[test]
fn a_failure_has_its_reason_before_its_status_says_so() {
    let door = Door::new(true, true);
    let paths = door.paths.clone();
    // The time of a status is read as the status is written.
    let reason_was_there = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&reason_was_there);
    let publish = catalogue_status_publisher(
        Arc::new(RealDoorFs),
        door.paths.clone(),
        owner(GENERATION),
        Arc::new(move || {
            let failure =
                read_catalogue_failure(Arc::new(RealDoorFs), &paths, &owner(GENERATION), "spark");
            seen.store(failure.is_some(), Ordering::SeqCst);
            7.0
        }),
    );
    let none = CatalogueFailureMeta::default();
    publish(
        "spark",
        CatalogueRunStatus::Failed,
        None,
        Some("refused"),
        &none,
    )
    .unwrap();
    assert!(reason_was_there.load(Ordering::SeqCst));
    publish("spark", CatalogueRunStatus::Ready, None, None, &none).unwrap();
    assert!(door.failure("spark").is_none());
}
