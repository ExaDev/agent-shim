//! What a request is answered with when the local state it is routed by, or the move request it asks for, cannot be read or written: retryable for a failure of the moment, the person's to fix for a fault of a file, never a path and never an unhandled failure.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::selectors::Lookup;
use agent_shim_core::stores::route_overrides::{RouteOverridesCache, RouteOverridesRead};
use agent_shim_door::pipeline::{Admission, AdmissionRequest, admit_launch};
use agent_shim_door::provider_route::{
    DoorConfigFs, LocalStateFault, ProviderRouteResolverDeps, RouteOverridesFn, SelectorStateLookup,
};
use agent_shim_door::registry::LiveSessionRegistry;
use agent_shim_door::selector_state::ConfigSelectorState;
use agent_shim_door::state::{
    FrontDoorSession, RealDoorFs, RouteContext, write_front_door_session, write_launch_route,
};
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

use crate::world::{Adjust, FaultyFs, LAUNCH, Sent, World, Z_OPUS, lines_saying, named};

const TRANSIENT: [&str; 7] = [
    "EMFILE", "ENFILE", "EAGAIN", "EIO", "EBUSY", "EINTR", "ENOSPC",
];

fn models() -> Value {
    json!({ "virtual": { "ranked": { "mode": "ordered", "members": ["z/glm-9"] } } })
}

fn overrides(deps: &mut ProviderRouteResolverDeps, table: Value) {
    deps.route_overrides = Some(Arc::new(move || {
        Ok(RouteOverridesRead::Table(table.clone()))
    }));
}

fn identity_scope() -> Value {
    json!({ "schemaVersion": 1, "identities": { "me": { "opus": "z/glm-me" } } })
}

/// Selector state every read of which fails.
struct Unreadable(LocalStateFault);

impl SelectorStateLookup for Unreadable {
    fn profile(&self, _: &str) -> Result<Lookup<Option<String>>, LocalStateFault> {
        Err(self.0.clone())
    }
    fn identity(&self, _: &str) -> Result<Lookup<Option<String>>, LocalStateFault> {
        Err(self.0.clone())
    }
    fn pool(&self, _: &str) -> Result<Lookup<()>, LocalStateFault> {
        Err(self.0.clone())
    }
    fn pool_pick(&self, _: &str) -> Result<Result<String, String>, LocalStateFault> {
        Err(self.0.clone())
    }
    fn same_login(&self, _: &str, _: &str) -> Result<Result<bool, String>, LocalStateFault> {
        Err(self.0.clone())
    }
}

/// Each port that reads the person's local state on the request path, with a request that reaches it.
fn ports(fault: &LocalStateFault) -> Vec<(&'static str, &'static str, Adjust)> {
    let of = || fault.clone();
    let (name, table, block, targets, usage, state) = (of(), of(), of(), of(), of(), of());
    vec![
        (
            "identity_name_of",
            "claude-opus-5-5",
            Box::new(move |deps, _| {
                overrides(deps, identity_scope());
                deps.identity_name_of = Some(Arc::new(move |_| Err(name.clone())));
            }),
        ),
        (
            "route_overrides",
            "claude-opus-5-5",
            Box::new(move |deps, _| {
                deps.route_overrides = Some(Arc::new(move || Err(table.clone())));
            }),
        ),
        (
            "models_for",
            "ranked",
            Box::new(move |deps, _| {
                deps.models_for = Some(Arc::new(move |_| Err(block.clone())));
            }),
        ),
        (
            "targets",
            "family:opus",
            Box::new(move |deps, _| {
                deps.targets = Some(Arc::new(move || Err(targets.clone())));
            }),
        ),
        (
            "usage_snapshot_of",
            "ranked",
            Box::new(move |deps, _| {
                deps.models_for = Some(Arc::new(|_| Ok(Some(models()))));
                deps.usage_snapshot_of = Some(Arc::new(move |_| Err(usage.clone())));
            }),
        ),
        (
            "selector_state",
            "auto/work/opus",
            Box::new(move |deps, _| {
                deps.selector_state = Some(Arc::new(Unreadable(state.clone())));
            }),
        ),
    ]
}

fn main_turn(model: &str) -> Sent<'_> {
    Sent {
        model,
        class: Some("main"),
        identity: Some("id-me"),
        ..Sent::default()
    }
}

#[tokio::test]
async fn a_local_file_no_port_can_read_is_the_persons_to_fix_and_reaches_no_provider() {
    for (port, model, adjust) in ports(&LocalStateFault::Config("EACCES".to_owned())) {
        let world = World::with(adjust).await;
        let answered = world.send(main_turn(model)).await;
        assert_eq!(answered.status, 400, "{port}: {}", answered.text);
        assert_eq!(
            answered.message(),
            "the front door could not read the local configuration this request is routed by (EACCES): agent-shim doctor says what is wrong",
            "{port}"
        );
        assert_eq!(world.upstream.models(), named(&[]), "{port}");
        assert_eq!(
            lines_saying(&world.logged(), "could not be used (EACCES)").len(),
            1,
            "{port}"
        );
    }
}

#[tokio::test]
async fn a_read_that_fails_for_the_moment_is_retryable_whichever_port_met_it() {
    for (port, model, adjust) in ports(&LocalStateFault::Transient("EMFILE".to_owned())) {
        let world = World::with(adjust).await;
        let answered = world.send(main_turn(model)).await;
        assert_eq!(answered.status, 503, "{port}: {}", answered.text);
        assert!(
            answered
                .message()
                .contains("(EMFILE); try the request again"),
            "{port}: {}",
            answered.text
        );
        assert!(!answered.text.contains("doctor"), "{port}");
        assert_eq!(world.upstream.models(), named(&[]), "{port}");
        assert_eq!(
            lines_saying(&world.logged(), "for the moment (EMFILE)").len(),
            1,
            "{port}"
        );
    }
}

#[tokio::test]
async fn a_file_where_the_identities_directory_belongs_is_named_by_its_code_alone() {
    let world = World::with(Box::new(|deps, paths| {
        std::fs::write(&paths.identities_dir, "not a directory").unwrap();
        overrides(deps, identity_scope());
        let fs = DoorConfigFs(Arc::new(RealDoorFs));
        let paths = paths.clone();
        deps.identity_name_of = Some(Arc::new(move |id| {
            agent_shim_core::stores::identities::IdentityNameReader::new()
                .require_name_of(&fs, &paths, id)
                .map_err(|error| LocalStateFault::from_config_error(&error))
        }));
    }))
    .await;
    let answered = world.send(main_turn("claude-opus-5-5")).await;
    assert_eq!(answered.status, 400, "{}", answered.text);
    assert!(answered.text.contains("ENOTDIR"), "{}", answered.text);
    assert!(!answered.text.contains(&world.paths.root));
}

#[tokio::test]
async fn an_identitys_name_is_read_only_when_an_identity_scope_could_decide_the_request() {
    let read = Arc::new(AtomicUsize::new(0));
    let table = json!({
        "schemaVersion": 1,
        "sessions": { "s-1": { "opus": "z/glm-session" } },
        "identities": { "me": { "opus": "z/glm-me", "sonnet": "z/glm-mine" } }
    });
    let world = World::with(Box::new({
        let read = Arc::clone(&read);
        move |deps, _| {
            overrides(deps, table);
            deps.identity_name_of = Some(Arc::new(move |_| {
                read.fetch_add(1, Ordering::SeqCst);
                Ok(Some("me".to_owned()))
            }));
        }
    }))
    .await;
    // The session's own override outranks the identity's, and no identity covers haiku.
    for model in ["claude-opus-5-5", "claude-haiku-4-5"] {
        world.send(main_turn(model)).await;
    }
    assert_eq!(read.load(Ordering::SeqCst), 0);
    world.send(main_turn("claude-sonnet-5-5")).await;
    assert_eq!(read.load(Ordering::SeqCst), 1);
    assert_eq!(world.upstream.models(), named(&["glm-session", "glm-mine"]));
    assert_eq!(world.anthropic_models(), named(&["claude-haiku-4-5"]));
}

/// The overrides as the door reads them, from a file whose reads fail while `failing`.
fn overrides_file(world_fs: &Arc<crate::world::FaultyFs>, file: PathBuf) -> RouteOverridesFn {
    let fs = DoorConfigFs(world_fs.clone());
    let cache = Mutex::new(RouteOverridesCache::new());
    Arc::new(move || {
        cache
            .lock()
            .unwrap()
            .read(&fs, &file, &mut |_| {})
            .map_err(|error| LocalStateFault::from_config_error(&error))
    })
}

/// A world whose overrides are a file on disk sending `opus` to `z/glm-9`, with the file and the file system its reads go through.
async fn world_with_overrides_file() -> (World, PathBuf, Arc<crate::world::FaultyFs>) {
    let fs = Arc::new(crate::world::FaultyFs::default());
    let file = Arc::new(Mutex::new(PathBuf::new()));
    let world = World::with(Box::new({
        let (fs, file) = (Arc::clone(&fs), Arc::clone(&file));
        move |deps, paths| {
            let path = PathBuf::from(&paths.route_overrides_file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                json!({ "schemaVersion": 1, "global": { "opus": "z/glm-9" } }).to_string(),
            )
            .unwrap();
            deps.route_overrides = Some(overrides_file(&fs, path.clone()));
            *file.lock().unwrap() = path;
        }
    }))
    .await;
    let file = file.lock().unwrap().clone();
    (world, file, fs)
}

#[tokio::test]
async fn a_read_of_the_overrides_that_fails_for_the_moment_is_never_kept() {
    let (world, file, fs) = world_with_overrides_file().await;
    for code in TRANSIENT {
        fs.fail(&file, Some(code));
        let refused = world.send(main_turn("claude-opus-5-5")).await;
        assert_eq!(refused.status, 503, "{code}: {}", refused.text);
        assert!(refused.text.contains(code) && !refused.text.contains("doctor"));
        assert!(!refused.text.contains(&*file.to_string_lossy()));
        fs.fail(&file, None);
    }
    assert_eq!(world.upstream.models(), named(&[]));
    assert_eq!(world.send(main_turn("claude-opus-5-5")).await.status, 200);
    assert_eq!(world.upstream.models(), named(&["glm-9"]));
}

#[tokio::test]
async fn an_overrides_file_that_cannot_be_read_is_the_persons_to_fix() {
    let (world, file, fs) = world_with_overrides_file().await;
    fs.fail(&file, Some("EACCES"));
    let refused = world.send(main_turn("claude-opus-5-5")).await;
    assert_eq!(refused.status, 400, "{}", refused.text);
    assert_eq!(
        refused.message(),
        "the route overrides file cannot be read (EACCES), so the door cannot tell where to route \"claude-opus-5-5\"; fix or remove the file (agent-shim doctor names what is wrong)"
    );
}

#[tokio::test]
async fn a_provider_whose_file_or_directory_cannot_be_read_just_now_is_retryable_then_served() {
    let world = World::start().await;
    let directory = PathBuf::from(&world.paths.providers_dir);
    for path in [world.provider_file("z"), directory.clone()] {
        for code in TRANSIENT {
            // An edit, so nothing kept from an earlier read answers for the file.
            let definition = std::fs::read_to_string(world.provider_file("z")).unwrap();
            std::fs::write(world.provider_file("z"), format!("{definition} ")).unwrap();
            // Two changes to a directory within one tick of the file system's clock look like one.
            let modified = || std::fs::metadata(&directory).unwrap().modified().unwrap();
            let before = modified();
            while modified() == before {
                std::fs::write(world.provider_file("touched"), "{}").unwrap();
                std::fs::remove_file(world.provider_file("touched")).unwrap();
            }
            world.fs.fail(&path, Some(code));
            let refused = world.send(main_turn("auto/provider:z/opus")).await;
            assert_eq!(refused.status, 503, "{code} {path:?}: {}", refused.text);
            assert!(!refused.text.contains("is invalid"));
            assert!(!refused.text.contains(&world.paths.providers_dir));
            world.fs.fail(&path, None);
        }
        world.upstream.seen.lock().unwrap().clear();
        let served = world.send(main_turn("auto/provider:z/opus")).await;
        assert_eq!(served.status, 200, "{}", served.text);
        assert_eq!(world.upstream.models(), named(&[Z_OPUS]));
    }
}

#[tokio::test]
async fn an_identity_header_that_names_no_identity_id_is_the_requests_own_fault() {
    let world = World::with(Box::new(|deps, _| {
        deps.models_for = Some(Arc::new(|_| Ok(Some(models()))));
    }))
    .await;
    let answered = world
        .send(Sent {
            model: "ranked",
            identity: Some(".secret-looking"),
            ..Sent::default()
        })
        .await;
    assert_eq!(answered.status, 400);
    assert!(answered.text.contains("x-agent-shim-identity"));
    assert!(!answered.text.contains("local configuration") && !answered.text.contains("doctor"));
    let logged = world.logged();
    assert_eq!(lines_saying(&logged, "x-agent-shim-identity").len(), 1);
    assert!(!logged.join("\n").contains(".secret-looking"));
    assert_eq!(world.upstream.models(), named(&[]));
}

#[tokio::test]
async fn a_selector_that_could_name_no_file_names_nothing() {
    let world = World::with(Box::new(|deps, paths| {
        deps.selector_state = Some(Arc::new(ConfigSelectorState {
            fs: Arc::new(DoorConfigFs(Arc::new(RealDoorFs))),
            paths: paths.clone(),
            now_ms: Arc::new(|| 0.0),
            home: paths.root.clone(),
        }));
    }))
    .await;
    for model in ["auto/../x", "auto/profile:../x/opus", "auto/a\u{0}b/opus"] {
        let answered = world.send(main_turn(model)).await;
        assert_eq!(answered.status, 400, "{model:?}: {}", answered.text);
        assert!(answered.text.contains("names no"), "{}", answered.text);
        assert!(!answered.text.contains("cannot be read") && !answered.text.contains("doctor"));
    }
}

/// A world whose session's supervisor is asked to move it, and answers `outcome`.
async fn world_moving(outcome: Result<bool, LocalStateFault>) -> (World, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let world = World::with(Box::new({
        let asked = Arc::clone(&asked);
        move |deps, _| {
            deps.models_for = Some(Arc::new(|_| {
                Ok(Some(
                    json!({ "virtual": { "opusAnywhere": { "mode": "ordered", "members": ["acct:work/opus"] } } }),
                ))
            }));
            deps.account_moves = Some(Arc::new(move |session, to, model| {
                asked
                    .lock()
                    .unwrap()
                    .push(format!("{session} {to} {model}"));
                let outcome = outcome.clone();
                Box::pin(async move { outcome })
            }));
        }
    }))
    .await;
    (world, asked)
}

#[tokio::test]
async fn a_move_request_that_failed_for_the_moment_is_retryable_and_names_the_relaunch() {
    for code in ["EMFILE", "ENOSPC"] {
        let (world, _) = world_moving(Err(LocalStateFault::Transient(code.to_owned()))).await;
        let answered = world.send(main_turn("acct:work/opus")).await;
        assert_eq!(answered.status, 503, "{}", answered.text);
        assert_eq!(
            answered.message(),
            format!(
                "the front door could not leave the request to move this session to identity \"work\" ({code}); try the request again, or start it there with: claude @work --resume"
            )
        );
        assert_eq!(
            lines_saying(&world.logged(), "could not leave a session's move request").len(),
            1
        );
    }
}

#[tokio::test]
async fn a_move_request_that_cannot_be_written_is_the_doors_own_failure() {
    for code in ["EROFS", "EACCES"] {
        let (world, _) = world_moving(Err(LocalStateFault::Config(code.to_owned()))).await;
        let answered = world.send(main_turn("acct:work/opus")).await;
        assert_eq!(answered.status, 500, "{}", answered.text);
        assert_eq!(
            answered.message(),
            format!(
                "the front door could not leave the request to move this session to identity \"work\" ({code}); start it there with: claude @work --resume"
            )
        );
    }
}

#[tokio::test]
async fn an_account_target_asks_for_the_move_and_says_what_is_happening() {
    let (world, asked) = world_moving(Ok(true)).await;
    for model in ["acct:work/opus", "opusAnywhere"] {
        let answered = world.send(main_turn(model)).await;
        assert_eq!(answered.status, 400);
        assert_eq!(
            answered.message(),
            "model \"opus\" runs under identity \"work\"; this session is being moved there and will resume with it"
        );
    }
    assert_eq!(*asked.lock().unwrap(), ["s-1 work opus", "s-1 work opus"]);
    let (world, _) = world_moving(Ok(false)).await;
    let answered = world.send(main_turn("acct:work/opus")).await;
    assert_eq!(
        answered.message(),
        "model \"opus\" runs under identity \"work\", which needs a relaunch this session cannot make; start it there with: claude @work --resume"
    );
}

#[tokio::test]
async fn a_catalogue_that_cannot_be_read_just_now_is_retryable_and_one_nobody_may_read_says_so() {
    let world = World::start().await;
    world.set_provider(
        "c",
        &json!({ "displayName": "C", "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "c-token" }] }, "catalogue": { "tier": "opus" } }),
    );
    let stored = Path::new(&world.paths.catalogue_dir).join("c.json");
    for code in TRANSIENT {
        world.fs.fail(&stored, Some(code));
        let refused = world.send(main_turn("c")).await;
        assert_eq!(refused.status, 503, "{code}: {}", refused.text);
        assert!(!refused.text.contains("permissions"));
    }
    world.fs.fail(&stored, Some("EACCES"));
    let refused = world.send(main_turn("c")).await;
    assert_eq!(refused.status, 400);
    assert_eq!(
        refused.message(),
        "provider \"c\" has no default model: its stored catalogue cannot be read (EACCES); fix the file's permissions or run `agent-shim provider models c --refresh`"
    );
}

#[tokio::test]
async fn an_edit_that_keeps_the_files_size_and_modification_time_is_read() {
    let world = World::start().await;
    let stamped = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
    for model in ["one", "two"] {
        world.set_provider(
            "e",
            &json!({ "displayName": "E", "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "e-token" }] }, "env": { "ANTHROPIC_DEFAULT_SONNET_MODEL": model } }),
        );
        std::fs::File::options()
            .append(true)
            .open(world.provider_file("e"))
            .and_then(|file| file.set_modified(stamped))
            .unwrap();
        assert_eq!(world.send(main_turn("e")).await.status, 200);
        // Past the step the file system's clock moves in.
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(world.upstream.models(), named(&["one", "two"]));
}

fn record_session(fs: &FaultyFs, directory: &Path, pid: u32, token: &str) {
    write_front_door_session(
        fs,
        directory,
        &FrontDoorSession {
            pid,
            started_at: 7,
            token: token.to_owned(),
            supervisor_pid: None,
            session_id: Some("s-1".to_owned()),
            identity: None,
            models: None,
            config_dir: None,
            claude_version: None,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn a_launch_registry_that_cannot_be_read_says_nothing_of_who_is_live() {
    let world = World::start().await;
    let fs = Arc::new(FaultyFs::default());
    let directory = PathBuf::from(&world.paths.frontdoor_sessions_dir);
    record_session(&fs, &directory, 41, "known");
    for unreadable in [directory.clone(), directory.join("42.json")] {
        let _ = std::fs::remove_file(directory.join("42.json"));
        let registry = Arc::new(LiveSessionRegistry::new(fs.clone(), directory.clone()));
        assert!(registry.admits("known").unwrap());
        record_session(&fs, &directory, 42, "later");
        let admit = admit_launch(Arc::clone(&registry));
        let asking = |token: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-agent-shim-auth", HeaderValue::from_str(token).unwrap());
            admit(&AdmissionRequest {
                url: "/v1/messages".to_owned(),
                headers: headers.clone(),
                forwardable: HeaderMap::new(),
            })
        };
        fs.fail(&unreadable, Some("EMFILE"));
        assert!(matches!(asking("later"), Admission::Transient(code) if code == "EMFILE"));
        // What was already read still answers, and nothing held is taken to have ended.
        assert!(matches!(asking("known"), Admission::Ok { .. }));
        assert!(registry.holds_launch(LAUNCH).unwrap());
        fs.fail(&unreadable, None);
        assert!(matches!(asking("later"), Admission::Ok { .. }));
        assert!(matches!(asking("nobody"), Admission::Rejected { .. }));
        fs.fail(&unreadable, Some("EMFILE"));
        assert!(registry.rescan().is_err());
        fs.fail(&unreadable, None);
        assert_eq!(registry.rescan().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn a_helper_is_never_sent_to_another_login_because_its_main_loops_route_could_not_be_read() {
    let world = World::start().await;
    let directory = Path::new(&world.paths.frontdoor_sessions_dir);
    record_session(&FaultyFs::default(), directory, LAUNCH.pid, "t");
    write_launch_route(&RealDoorFs, directory, LAUNCH, &RouteContext::provider("z")).unwrap();
    let helper = || Sent {
        model: "claude-haiku-4-5",
        class: Some("auxiliary"),
        ..Sent::default()
    };
    let stored = directory.join("41.route.json");
    world.fs.fail(&stored, Some("EMFILE"));
    assert_eq!(world.send(helper()).await.status, 503);
    world.fs.fail(&stored, None);
    assert_eq!(world.send(helper()).await.status, 200);
    assert_eq!(world.upstream.models(), named(&["glm-haiku"]));
    assert_eq!(world.anthropic_models(), named(&[]));
}
