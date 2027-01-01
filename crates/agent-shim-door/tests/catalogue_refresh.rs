//! Refreshes of a provider's stored model list, over real files.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use agent_shim_core::codex_core::auth::CodexCredentials;
use agent_shim_core::launcher_core::catalogue::{
    CatalogueCache, catalogue_binding_path, catalogue_cache_path, catalogue_matches_settings,
    catalogue_settings_fingerprint, catalogue_settings_path, parse_catalogue_cache,
    parse_catalogue_settings,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::catalogue_refresh::{RefreshCatalogueDeps, refresh_provider_catalogue};
use agent_shim_door::codex::{CodexAuthError, CodexAuthStore, CodexLogins};
use agent_shim_door::keepers::{
    CatalogueFetch, CatalogueFetchResponse, CatalogueOwner, parse_catalogue_binding,
};
use agent_shim_door::provider_route::{RealAsyncCredentialPort, SharedCredentialResolver};
use agent_shim_door::state::{
    DoorFs, FileFingerprint, FrontDoorState, RealDoorFs, write_front_door_codex_home,
    write_front_door_state,
};
use serde_json::{Value, json};

const GENERATION: &str = "10000000-0000-4000-8000-000000000001";
const DOOR: u32 = 4242;
const HTTP_UNAUTHORIZED: u16 = 401;

type Hook = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

fn run(hook: &Hook) {
    if let Some(hook) = hook.lock().unwrap().as_ref() {
        hook();
    }
}

/// The real files, with something happening after each write of a model list.
struct Files {
    after_list: Hook,
    list: PathBuf,
}

impl DoorFs for Files {
    fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        RealDoorFs.read_file_utf8(path)
    }
    fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
        RealDoorFs.write_file_private(path, content)?;
        if path == self.list {
            run(&self.after_list);
        }
        Ok(())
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

/// A provider that lists one model, refusing the tokens in `refused`, with something happening while it answers.
#[derive(Default)]
struct Lists {
    during: Hook,
    refused: Mutex<Vec<String>>,
    /// The status and body to answer with instead of a list.
    instead: Mutex<Option<(u16, Value)>>,
    asked: Mutex<Vec<(String, BTreeMap<String, String>)>>,
}

impl CatalogueFetch for Lists {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        _timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<CatalogueFetchResponse, String>> + Send + 'a>> {
        Box::pin(async move {
            run(&self.during);
            let refused = headers.get("authorization").is_some_and(|sent| {
                let refused = self.refused.lock().unwrap();
                refused.iter().any(|token| sent.ends_with(token))
            });
            self.asked.lock().unwrap().push((url.to_owned(), headers));
            if let Some((status, body)) = self.instead.lock().unwrap().clone() {
                return Ok(CatalogueFetchResponse {
                    status,
                    body,
                    located: Some(false),
                });
            }
            Ok(CatalogueFetchResponse {
                status: if refused { HTTP_UNAUTHORIZED } else { 200 },
                body: json!({
                    "data": [{ "id": "served" }],
                    "models": [{ "slug": "served", "visibility": "list" }],
                }),
                located: Some(false),
            })
        })
    }
}

/// A saved login, renewed by rewriting its file.
struct Login {
    file: PathBuf,
    account: &'static str,
}

impl Login {
    fn read(&self) -> CodexCredentials {
        CodexCredentials {
            access_token: std::fs::read_to_string(&self.file).unwrap(),
            account_id: Some(self.account.to_owned()),
        }
    }
}

impl CodexAuthStore for Login {
    fn current<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async { Ok(self.read()) })
    }
    fn refresh<'a>(
        &'a self,
        _rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async {
            std::fs::write(&self.file, "renewed").unwrap();
            Ok(self.read())
        })
    }
}

struct World {
    root: PathBuf,
    paths: LayoutPaths,
    after_list: Hook,
    lists: Arc<Lists>,
    clock: Arc<Mutex<f64>>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn serve(paths: &LayoutPaths, pid: u32, generation: &str) {
    let state = FrontDoorState {
        supervisor_pid: Some(pid),
        port: Some(1234),
        ..FrontDoorState::default()
    };
    write_front_door_state(&RealDoorFs, Path::new(&paths.frontdoor_state_file), &state).unwrap();
    write_front_door_codex_home(
        &RealDoorFs,
        Path::new(&paths.frontdoor_dir),
        pid,
        "/codex",
        generation,
    )
    .unwrap();
}

impl World {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("refresh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = LayoutPaths::build(&root.join("state").to_string_lossy());
        for dir in [
            &paths.providers_dir,
            &paths.catalogue_dir,
            &paths.frontdoor_dir,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let home = root.join(".codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("auth.json"), "cli-token").unwrap();
        let sign_in = Path::new(&paths.chatgpt_sign_in_file);
        std::fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
        std::fs::write(sign_in, "sign-in-token").unwrap();
        serve(&paths, DOOR, GENERATION);
        Self {
            root,
            paths,
            after_list: Hook::default(),
            lists: Arc::default(),
            clock: Arc::new(Mutex::new(1_000.0)),
        }
    }

    fn provider(&self, name: &str, definition: &Value) -> Value {
        let file = Path::new(&self.paths.providers_dir).join(format!("{name}.json"));
        std::fs::write(file, definition.to_string()).unwrap();
        definition.clone()
    }

    fn http(&self, base_url: &str) -> Value {
        self.provider(
            "h",
            &json!({
                "displayName": "H",
                "baseUrl": base_url,
                "credential": { "sources": [{ "literal": "placeholder" }] },
                "catalogue": { "tier": "sonnet" },
            }),
        )
    }

    /// Puts a `codex` command that says `version` on the path the refresh looks in.
    fn codex_command(&self, version: &str) {
        let file = self.root.join("bin/codex");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn cli_login(&self) -> PathBuf {
        self.root.join(".codex/auth.json")
    }

    async fn refresh_for(
        &self,
        name: &str,
        owner: Option<CatalogueOwner>,
    ) -> Result<CatalogueCache, String> {
        *self.clock.lock().unwrap() += 1.0;
        let clock = Arc::clone(&self.clock);
        let login = |file: PathBuf, account| -> Arc<dyn CodexAuthStore> {
            Arc::new(Login { file, account })
        };
        let deps = RefreshCatalogueDeps {
            paths: self.paths.clone(),
            fs: Arc::new(Files {
                after_list: Arc::clone(&self.after_list),
                list: PathBuf::from(catalogue_cache_path(&self.paths.catalogue_dir, name, None)),
            }),
            owner,
            fetch: Arc::clone(&self.lists) as Arc<dyn CatalogueFetch>,
            cred_port: Arc::new(RealAsyncCredentialPort::without_cache(
                self.root.to_string_lossy(),
            )),
            resolver: Arc::new(SharedCredentialResolver::new()),
            env: BTreeMap::from([(
                "PATH".to_owned(),
                self.root.join("bin").to_string_lossy().into_owned(),
            )]),
            home: self.root.clone(),
            codex_logins: CodexLogins {
                codex_cli: login(self.cli_login(), "cli-account"),
                chatgpt_sign_in: login(
                    PathBuf::from(&self.paths.chatgpt_sign_in_file),
                    "sign-in-account",
                ),
            },
            now_ms: Arc::new(move || *clock.lock().unwrap()),
        };
        refresh_provider_catalogue(name, &deps)
            .await
            .map_err(|error| error.message)
    }

    async fn refresh(&self, name: &str) -> Result<CatalogueCache, String> {
        self.refresh_for(name, Some(door())).await
    }

    fn read(file: &str) -> Option<String> {
        std::fs::read_to_string(file).ok()
    }

    fn digest(&self) -> Option<String> {
        Self::read(&catalogue_settings_path(&self.paths.catalogue_dir, "h"))
    }

    fn digest_settings(&self) -> Option<String> {
        parse_catalogue_settings(self.digest().as_deref()).map(|digest| digest.settings)
    }

    /// The models the door would list for `h` as `definition`.
    fn listed(&self, definition: &Value) -> Vec<String> {
        let list = Self::read(&catalogue_cache_path(&self.paths.catalogue_dir, "h", None));
        let digest = parse_catalogue_settings(self.digest().as_deref());
        parse_catalogue_cache(list.as_deref())
            .filter(|list| catalogue_matches_settings(digest.as_ref(), list.fetched_at, definition))
            .map(|list| list.models.into_iter().map(|model| model.id).collect())
            .unwrap_or_default()
    }
}

fn door() -> CatalogueOwner {
    CatalogueOwner {
        pid: DOOR,
        generation: GENERATION.to_owned(),
    }
}

fn owner_key() -> Option<(u32, &'static str)> {
    Some((DOOR, GENERATION))
}

fn set(hook: &Hook, action: impl Fn() + Send + 'static) {
    *hook.lock().unwrap() = Some(Box::new(action));
}

const DOOR_CHANGED: &str = "front door changed during catalogue refresh";

#[tokio::test]
async fn a_list_is_stored_with_the_settings_it_was_fetched_under() {
    let world = World::new("stored");
    let definition = world.http("https://one.example");
    world.refresh("h").await.unwrap();
    assert_eq!(
        world.digest_settings(),
        Some(catalogue_settings_fingerprint(&definition))
    );
    assert_eq!(world.listed(&definition), ["served"]);
}

#[tokio::test]
async fn nothing_is_stored_once_another_door_serves() {
    for (pid, generation) in [
        (DOOR + 1, GENERATION),
        (DOOR, "20000000-0000-4000-8000-000000000002"),
    ] {
        let world = World::new(&format!("another-{pid}-{}", &generation[..1]));
        world.http("https://one.example");
        world.refresh("h").await.unwrap();
        let before = world.digest();
        let paths = world.paths.clone();
        set(&world.lists.during, move || serve(&paths, pid, generation));
        assert_eq!(world.refresh("h").await.unwrap_err(), DOOR_CHANGED);
        assert_eq!(world.digest(), before, "the earlier digest stands");
    }
}

#[tokio::test]
async fn a_refresh_stopped_between_its_writes_leaves_a_list_nothing_reads() {
    let world = World::new("stopped");
    let first = world.http("https://one.example");
    world.refresh("h").await.unwrap();
    let paths = world.paths.clone();
    set(&world.after_list, move || {
        serve(&paths, DOOR + 1, GENERATION)
    });
    assert_eq!(world.refresh("h").await.unwrap_err(), DOOR_CHANGED);
    assert_eq!(world.digest(), None);

    serve(&world.paths, DOOR, GENERATION);
    *world.after_list.lock().unwrap() = None;
    world.refresh("h").await.unwrap();
    world.http("https://two.example");
    // A directory where the digest goes refuses its write, whoever runs the test.
    let digest = catalogue_settings_path(&world.paths.catalogue_dir, "h");
    set(&world.after_list, move || {
        std::fs::create_dir_all(Path::new(&digest).join("in-the-way")).unwrap();
    });
    world.refresh("h").await.unwrap_err();
    assert_eq!(
        world.listed(&first),
        Vec::<String>::new(),
        "the second server's list is not taken for the first's"
    );
}

#[tokio::test]
async fn a_list_another_refresh_rewrote_is_not_read_under_this_ones_digest() {
    let world = World::new("rewritten");
    let definition = world.http("https://one.example");
    world.refresh("h").await.unwrap();
    let earlier = world.digest().unwrap();
    world.refresh("h").await.unwrap();
    assert_eq!(world.listed(&definition), ["served"]);
    std::fs::write(
        catalogue_settings_path(&world.paths.catalogue_dir, "h"),
        earlier,
    )
    .unwrap();
    assert_eq!(world.listed(&definition), Vec::<String>::new());
}

#[tokio::test]
async fn a_codex_list_is_asked_for_with_its_own_login_and_bound_to_it() {
    let world = World::new("codex");
    world.codex_command("codex-cli 1.2.3");
    for (name, login, token, url) in [
        (
            "cli",
            "codex-cli",
            "cli-token",
            "https://chatgpt.com/backend-api/codex/models?client_version=1.2.3",
        ),
        (
            "sign-in",
            "chatgpt-sign-in",
            "sign-in-token",
            "https://api.openai.com/v1/models",
        ),
    ] {
        world.provider(
            name,
            &json!({ "kind": "codex", "displayName": name, "credential": { "sources": [{ "literal": "placeholder" }] }, "codex": { "login": login } }),
        );
        let source = if name == "cli" {
            world.cli_login().to_string_lossy().into_owned()
        } else {
            world.paths.chatgpt_sign_in_file.clone()
        };
        for owner in [Some(door()), None] {
            let key = owner.as_ref().and_then(|_| owner_key());
            let cache = world.refresh_for(name, owner).await.unwrap();
            let (asked, headers) = world.lists.asked.lock().unwrap().pop().unwrap();
            assert_eq!(asked, url);
            assert_eq!(headers["authorization"], format!("Bearer {token}"));
            let account = headers.get("chatgpt-account-id").map(String::as_str);
            assert_eq!(account, (name == "cli").then_some("cli-account"));

            let directory = &world.paths.catalogue_dir;
            let stored = World::read(&catalogue_cache_path(directory, name, key));
            let stored = parse_catalogue_cache(stored.as_deref()).expect("a stored list");
            assert_eq!(stored.supervisor_pid, key.map(|(pid, _)| pid));
            assert_eq!(stored.credential_fingerprint, cache.credential_fingerprint);
            let binding = World::read(&catalogue_binding_path(directory, name, key));
            let binding = parse_catalogue_binding(binding.as_deref()).expect("a binding");
            assert_eq!(Some(binding.fingerprint), cache.credential_fingerprint);
            assert_eq!(binding.source, source);
            assert_eq!(
                Some(binding.revision),
                RealDoorFs.revision(Path::new(&source)).unwrap()
            );
        }
    }
}

#[tokio::test]
async fn a_codex_list_is_not_stored_for_a_login_that_changed_meanwhile() {
    let world = World::new("codex-changed");
    world.codex_command("codex-cli 1.2.3");
    world.provider("c", &json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "literal": "placeholder" }] } }));
    let list = catalogue_cache_path(&world.paths.catalogue_dir, "c", owner_key());

    let file = world.cli_login();
    set(&world.lists.during, move || {
        // The same login, in a file another program has replaced.
        let beside = file.with_extension("new");
        std::fs::write(&beside, "cli-token").unwrap();
        std::fs::rename(&beside, &file).unwrap();
    });
    let refused = world.refresh("c").await.unwrap_err();
    assert_eq!(refused, "Codex login changed during catalogue refresh");

    let file = world.cli_login();
    set(&world.lists.during, move || {
        std::fs::write(&file, "another").unwrap()
    });
    let refused = world.refresh("c").await.unwrap_err();
    assert_eq!(refused, "Codex account changed during catalogue refresh");
    assert_eq!(World::read(&list), None);

    // A renewal the refresh asked for is no change.
    *world.lists.during.lock().unwrap() = None;
    world
        .lists
        .refused
        .lock()
        .unwrap()
        .push("another".to_owned());
    world.refresh("c").await.unwrap();
    assert!(World::read(&list).is_some());
}

#[tokio::test]
async fn a_codex_list_needs_the_version_of_the_codex_command() {
    let world = World::new("codex-version");
    world.provider("c", &json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "literal": "placeholder" }] } }));
    let unavailable = "Codex CLI version is unavailable";
    assert_eq!(world.refresh("c").await.unwrap_err(), unavailable);
    world.codex_command("not codex-cli 1.2.3");
    assert_eq!(world.refresh("c").await.unwrap_err(), unavailable);
    assert!(world.lists.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_that_lists_nothing_leaves_the_stored_list_in_place() {
    let world = World::new("no-list");
    let definition = world.http("https://one.example");
    world.provider("c", &json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "literal": "placeholder" }] }, "codex": { "login": "chatgpt-sign-in" } }));
    world.refresh("h").await.unwrap();
    world.refresh("c").await.unwrap();
    let list = catalogue_cache_path(&world.paths.catalogue_dir, "c", owner_key());
    let stored = World::read(&list);
    assert!(stored.is_some());
    for (answer, refusal) in [
        (
            (500, Value::Null),
            "Codex model catalogue returned HTTP 500",
        ),
        (
            (200, json!({ "error": "not a model list" })),
            "invalid Codex model catalogue: models must be an array",
        ),
    ] {
        *world.lists.instead.lock().unwrap() = Some(answer);
        world.refresh("h").await.unwrap_err();
        assert_eq!(world.listed(&definition), ["served"]);
        assert_eq!(world.refresh("c").await.unwrap_err(), refusal);
        assert_eq!(World::read(&list), stored);
    }
}

#[tokio::test]
async fn a_codex_list_is_not_stored_without_its_binding() {
    let world = World::new("no-binding");
    world.provider("c", &json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "literal": "placeholder" }] }, "codex": { "login": "chatgpt-sign-in" } }));
    let directory = &world.paths.catalogue_dir;
    // A directory where the binding goes refuses its write, whoever runs the test.
    let binding = catalogue_binding_path(directory, "c", owner_key());
    std::fs::create_dir_all(Path::new(&binding).join("in-the-way")).unwrap();
    world.refresh("c").await.unwrap_err();
    let list = catalogue_cache_path(directory, "c", owner_key());
    assert_eq!(World::read(&list), None);
}

#[tokio::test]
async fn a_provider_with_no_list_or_no_credential_is_refused_before_any_request() {
    let world = World::new("refused");
    let block = json!({ "sources": [{ "env": "TOKEN" }] });
    world.provider(
        "plain",
        &json!({ "displayName": "P", "baseUrl": "https://a.example", "credential": block }),
    );
    world.provider("router", &json!({ "kind": "router", "displayName": "R" }));
    world.provider("unset", &json!({ "displayName": "U", "baseUrl": "https://a.example", "credential": block, "catalogue": { "tier": "sonnet" } }));
    for (name, refusal) in [
        ("missing", "no provider named \"missing\""),
        (
            "plain",
            "provider \"plain\" has no catalogue configured: set one with `agent-shim provider set plain --catalogue-tier <tier>`",
        ),
        (
            "router",
            "provider \"router\" has no catalogue configured: set one with `agent-shim provider set router --catalogue-tier <tier>`",
        ),
        (
            "unset",
            "provider unset has no usable credential: env TOKEN is unset or empty",
        ),
    ] {
        assert_eq!(world.refresh(name).await.unwrap_err(), refusal);
    }
    assert!(world.lists.asked.lock().unwrap().is_empty());
}
