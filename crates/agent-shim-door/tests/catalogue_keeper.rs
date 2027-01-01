//! When the door refreshes a provider's model list, what it records of a refresh that runs, ends or fails, and what it does when a file, a login or a write fails.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use agent_shim_core::launcher_core::catalogue::{
    CATALOGUE_MAX_AGE_MS, CATALOGUE_RETRY_MS, catalogue_settings_fingerprint,
    catalogue_settings_text,
};
use agent_shim_door::keepers::{
    CatalogueFailureMeta, CatalogueKeeper, CatalogueKeeperDeps, CatalogueRunStatus, RefreshError,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

const START: f64 = CATALOGUE_MAX_AGE_MS * 2.0;
const SUPERVISOR: u32 = 2;
const UNREADABLE: &str = "stored catalogue cannot be read (EACCES)";

type Stored = Result<Option<String>, String>;

/// What the keeper reads, which a test changes between ticks, and every call it makes.
struct World {
    now: f64,
    providers: Result<Vec<(String, Value)>, String>,
    cache: BTreeMap<String, Stored>,
    /// The digest file of a provider, or the provider's own digest of its stored list where a test names none.
    digest: BTreeMap<String, Stored>,
    account: Result<Option<String>, String>,
    /// How the next refreshes end; the last one is how every later refresh ends.
    outcomes: VecDeque<Result<(), RefreshError>>,
    unwritable: Option<CatalogueRunStatus>,
    refreshed: Vec<String>,
    cache_asked: Vec<(String, Value)>,
    digest_asked: Vec<String>,
    accounts_asked: Vec<Value>,
    published: Vec<Published>,
    log: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Published {
    name: String,
    status: CatalogueRunStatus,
    account: Option<String>,
    reason: Option<String>,
    failure: CatalogueFailureMeta,
}

struct Rig {
    world: Arc<Mutex<World>>,
    keeper: CatalogueKeeper,
}

fn http() -> Value {
    json!({ "displayName": "A", "baseUrl": "https://a.example", "credential": { "sources": [{ "env": "TOKEN" }] }, "catalogue": { "tier": "sonnet" } })
}

fn codex() -> Value {
    json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "env": "TOKEN" }] } })
}

fn without(key: &str) -> Value {
    let mut provider = http();
    provider.as_object_mut().expect("an object").remove(key);
    provider
}

fn with(pointer: &str, value: Value) -> Value {
    edited(&http(), pointer, value)
}

fn edited(provider: &Value, pointer: &str, value: Value) -> Value {
    let mut provider = provider.clone();
    let (parent, key) = pointer.rsplit_once('/').expect("a pointer");
    let parent = provider.pointer_mut(parent).expect("a parent");
    match parent {
        Value::Array(items) => items[key.parse::<usize>().expect("an index")] = value,
        _ => parent[key] = value,
    }
    provider
}

fn list_at(fetched_at: f64) -> String {
    json!({ "fetchedAt": fetched_at, "url": "https://a.example/v1/models", "models": [{ "id": "m" }] })
        .to_string()
}

fn bound_list(account: &str, supervisor: u32) -> String {
    json!({ "fetchedAt": START, "url": "https://c.example/models", "models": [{ "id": "m" }], "credentialFingerprint": account, "supervisorPid": supervisor })
        .to_string()
}

fn own_digest(fetched_at: f64) -> String {
    catalogue_settings_text(&catalogue_settings_fingerprint(&http()), fetched_at)
}

fn failing(message: &str, redirected: bool) -> Result<(), RefreshError> {
    Err(RefreshError {
        message: message.to_owned(),
        redirected,
    })
}

fn eacces() -> Stored {
    Err("EACCES".to_owned())
}

fn rig(providers: &[(&str, Value)]) -> Rig {
    rig_holding(providers, None)
}

/// A keeper over a clock the test moves. A refresh ends at once, or when `gate` is notified.
fn rig_holding(providers: &[(&str, Value)], gate: Option<Arc<Notify>>) -> Rig {
    let world = Arc::new(Mutex::new(World {
        now: START,
        providers: Ok(named(providers)),
        cache: BTreeMap::new(),
        digest: BTreeMap::new(),
        account: Ok(None),
        outcomes: VecDeque::from([Ok(())]),
        unwritable: None,
        refreshed: Vec::new(),
        cache_asked: Vec::new(),
        digest_asked: Vec::new(),
        accounts_asked: Vec::new(),
        published: Vec::new(),
        log: Vec::new(),
    }));
    let of = |world: &Arc<Mutex<World>>| Arc::clone(world);
    let (listed, cached, digests, refreshing, accounts, clock, logged, statuses) = (
        of(&world),
        of(&world),
        of(&world),
        of(&world),
        of(&world),
        of(&world),
        of(&world),
        of(&world),
    );
    let keeper = CatalogueKeeper::new(CatalogueKeeperDeps {
        supervisor_pid: SUPERVISOR,
        providers: Arc::new(move || listed.lock().expect("world").providers.clone()),
        read_cache: Arc::new(move |name, provider| {
            let mut world = cached.lock().expect("world");
            world.cache_asked.push((name.to_owned(), provider.clone()));
            world.cache.get(name).cloned().unwrap_or(Ok(None))
        }),
        read_settings: Arc::new(move |name| {
            let mut world = digests.lock().expect("world");
            world.digest_asked.push(name.to_owned());
            if let Some(digest) = world.digest.get(name) {
                return digest.clone();
            }
            let Some(Ok(Some(list))) = world.cache.get(name) else {
                return Ok(None);
            };
            let list: Value = serde_json::from_str(list).expect("a list");
            Ok(list["fetchedAt"].as_f64().map(own_digest))
        }),
        refresh: Arc::new(move |name| {
            let outcome = {
                let mut world = refreshing.lock().expect("world");
                world.refreshed.push(name);
                let next = world.outcomes.pop_front().expect("an outcome");
                if world.outcomes.is_empty() {
                    world.outcomes.push_back(next.clone());
                }
                next
            };
            let gate = gate.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                outcome
            })
        }),
        credential_fingerprint: Some(Arc::new(move |provider| {
            let mut world = accounts.lock().expect("world");
            world.accounts_asked.push(provider.clone());
            if provider["kind"] == "codex" {
                world.account.clone()
            } else {
                Ok(None)
            }
        })),
        now_ms: Arc::new(move || clock.lock().expect("world").now),
        log: Arc::new(move |line| logged.lock().expect("world").log.push(line.to_owned())),
        publish_status: Some(Arc::new(move |name, status, account, reason, failure| {
            let mut world = statuses.lock().expect("world");
            if world.unwritable == Some(status) {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            world.published.push(Published {
                name: name.to_owned(),
                status,
                account: account.map(str::to_owned),
                reason: reason.map(str::to_owned),
                failure: failure.clone(),
            });
            Ok(())
        })),
    });
    Rig { world, keeper }
}

fn named(providers: &[(&str, Value)]) -> Vec<(String, Value)> {
    (providers.iter())
        .map(|(name, provider)| ((*name).to_owned(), provider.clone()))
        .collect()
}

impl Rig {
    fn set(&self, change: impl FnOnce(&mut World)) {
        change(&mut self.world.lock().expect("world"));
    }

    fn read<T>(&self, read: impl FnOnce(&World) -> T) -> T {
        read(&self.world.lock().expect("world"))
    }

    fn refreshes(&self) -> usize {
        self.read(|world| world.refreshed.len())
    }

    /// Every status recorded, as `name status` with the reason of a failure.
    fn story(&self) -> Vec<String> {
        self.read(|world| {
            (world.published.iter())
                .map(|entry| {
                    let status = match entry.status {
                        CatalogueRunStatus::Running => "running",
                        CatalogueRunStatus::Ready => "ready",
                        CatalogueRunStatus::Failed => "failed",
                    };
                    let reason = entry.reason.as_ref();
                    let reason = reason.map_or_else(String::new, |reason| format!(": {reason}"));
                    format!("{} {status}{reason}", entry.name)
                })
                .collect()
        })
    }
}

#[tokio::test]
async fn only_a_provider_that_asks_for_a_list_and_has_none_is_refreshed() {
    let rig = rig(&[("a", http()), ("b", without("catalogue")), ("c", codex())]);
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.read(|world| world.refreshed.clone()), ["a", "c"]);
    assert_eq!(rig.keeper.status("a"), None);
    assert_eq!(
        rig.read(|world| world.cache_asked.clone()),
        named(&[("a", http()), ("c", codex())])
    );
    assert_eq!(
        rig.read(|world| world.accounts_asked.clone()),
        [http(), codex()]
    );
}

#[tokio::test]
async fn a_list_is_refreshed_once_it_is_as_old_as_the_limit_or_unreadable_as_a_list() {
    let rig = rig(&[("a", http())]);
    rig.set(|world| {
        let list = list_at(START - CATALOGUE_MAX_AGE_MS + 1.0);
        world.cache.insert("a".to_owned(), Ok(Some(list)));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 0);
    rig.set(|world| world.now += 1.0);
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 1);
    rig.set(|world| {
        world.now = START;
        let text = "not a list".to_owned();
        world.cache.insert("a".to_owned(), Ok(Some(text)));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 2);
}

#[tokio::test]
async fn a_list_is_used_only_with_the_digest_of_the_providers_own_settings() {
    let others: [Option<String>; 4] = [
        Some(catalogue_settings_text("settings-of-another-server", START)),
        Some(own_digest(START - 1.0)),
        None,
        Some("{ not json".to_owned()),
    ];
    for digest in others {
        let rig = rig(&[("first", http()), ("second", http())]);
        rig.set(|world| {
            for name in ["first", "second"] {
                world
                    .cache
                    .insert(name.to_owned(), Ok(Some(list_at(START))));
            }
            world.digest.insert("first".to_owned(), Ok(digest.clone()));
        });
        rig.keeper.tick_and_wait().await;
        assert_eq!(
            rig.read(|world| world.refreshed.clone()),
            ["first"],
            "{digest:?}"
        );
        assert_eq!(
            rig.read(|world| world.digest_asked.clone()),
            ["first", "second"]
        );
        rig.set(|world| {
            let own = Ok(Some(own_digest(START)));
            world.digest.insert("first".to_owned(), own);
        });
        rig.keeper.tick_and_wait().await;
        assert_eq!(rig.refreshes(), 1, "{digest:?}");
    }
}

#[tokio::test]
async fn a_codex_list_is_used_only_for_its_account_and_the_door_that_fetched_it() {
    let rows = [
        (Some(bound_list("account", SUPERVISOR)), Some("account"), 0),
        (Some(bound_list("old", SUPERVISOR)), Some("account"), 1),
        (Some(bound_list("account", 1)), Some("account"), 1),
        (Some(list_at(START)), None, 1),
        (None, Some("account"), 1),
    ];
    for (list, account, refreshes) in rows {
        let rig = rig(&[("c", codex())]);
        rig.set(|world| {
            world.cache.insert("c".to_owned(), Ok(list.clone()));
            world.account = Ok(account.map(str::to_owned));
        });
        rig.keeper.tick_and_wait().await;
        assert_eq!(rig.refreshes(), refreshes, "{list:?} {account:?}");
        assert!(rig.read(|world| world.digest_asked.is_empty()));
    }
}

#[tokio::test]
async fn one_refresh_of_a_provider_runs_at_a_time() {
    let gate = Arc::new(Notify::new());
    let rig = rig_holding(&[("a", http())], Some(Arc::clone(&gate)));
    let running = rig.keeper.tick();
    assert!(rig.keeper.tick().is_empty());
    assert_eq!(rig.keeper.status("a"), Some(CatalogueRunStatus::Running));
    assert_eq!(rig.story(), ["a running"]);

    // Files that become unreadable and readable again while it runs do not make it ready.
    rig.set(|world| {
        world.cache.insert("a".to_owned(), eacces());
    });
    assert!(rig.keeper.tick().is_empty());
    rig.set(|world| {
        world.cache.insert("a".to_owned(), Ok(None));
    });
    assert!(rig.keeper.tick().is_empty());
    assert_eq!(
        rig.story(),
        ["a running".to_owned(), format!("a failed: {UNREADABLE}")]
    );

    gate.notify_one();
    for refresh in running {
        refresh.await.expect("the refresh ended");
    }
    assert_eq!(rig.keeper.status("a"), None);
    assert_eq!(rig.keeper.tick().len(), 1);
}

#[tokio::test]
async fn what_a_refresh_does_is_recorded_with_the_account_it_ran_for() {
    let settings = Some(catalogue_settings_fingerprint(&http()));
    for (redirected, reason) in [
        (true, "no catalogue: status 308"),
        (false, "no catalogue: status 500"),
    ] {
        let rig = rig(&[("a", http()), ("c", codex())]);
        rig.set(|world| {
            world.account = Ok(Some("account".to_owned()));
            world.outcomes = VecDeque::from([failing(reason, redirected)]);
        });
        rig.keeper.tick_and_wait().await;
        for (name, account, settings) in [
            ("a", None, settings.clone()),
            ("c", Some("account".to_owned()), None),
        ] {
            let entry = |status, reason: Option<&str>, failure: CatalogueFailureMeta| Published {
                name: name.to_owned(),
                status,
                account: account.clone(),
                reason: reason.map(str::to_owned),
                failure,
            };
            let story: Vec<Published> = rig.read(|world| {
                let entries = world.published.iter();
                entries
                    .filter(|entry| entry.name == name)
                    .cloned()
                    .collect()
            });
            let failure = CatalogueFailureMeta {
                redirected,
                settings,
            };
            assert_eq!(
                story,
                [
                    entry(
                        CatalogueRunStatus::Running,
                        None,
                        CatalogueFailureMeta::default()
                    ),
                    entry(CatalogueRunStatus::Failed, Some(reason), failure),
                ]
            );
            assert_eq!(rig.keeper.status(name), Some(CatalogueRunStatus::Failed));
        }
        assert!(rig.read(|world| world.log.contains(&format!(
            "catalogue refresh for provider a failed: {reason}"
        ))));
    }
    let rig = rig(&[("a", http())]);
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.story(), ["a running", "a ready"]);
}

#[tokio::test]
async fn a_failed_refresh_is_tried_again_after_the_retry_period() {
    let rig = rig(&[("a", http())]);
    rig.set(|world| world.outcomes = VecDeque::from([failing("unreachable", false), Ok(())]));
    rig.keeper.tick_and_wait().await;
    rig.set(|world| {
        world.now += CATALOGUE_RETRY_MS - 1.0;
        // What a list shows is no part of what a refresh asks for.
        let filtered = json!({ "tier": "sonnet", "include": ["m*"], "exclude": ["x"] });
        world.providers = Ok(named(&[("a", with("/catalogue", filtered))]));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 1);
    rig.set(|world| world.now += 1.0);
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 2);
    assert_eq!(rig.keeper.status("a"), None);
}

#[tokio::test]
async fn a_clock_that_steps_back_holds_a_failure_for_one_retry_period_from_the_step() {
    let rig = rig(&[("a", http())]);
    rig.set(|world| world.outcomes = VecDeque::from([failing("unreachable", false)]));
    rig.keeper.tick_and_wait().await;
    rig.set(|world| world.now -= 2.0 * CATALOGUE_RETRY_MS);
    for _ in 0..5 {
        rig.set(|world| world.now += 1.0);
        rig.keeper.tick_and_wait().await;
    }
    assert_eq!(rig.refreshes(), 1);
    rig.set(|world| world.now += CATALOGUE_RETRY_MS);
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 2);
}

#[tokio::test]
async fn an_edit_to_what_a_refresh_depends_on_ends_the_wait_after_a_failure() {
    let sources = json!([
        { "env": "TOKEN" },
        { "file": "/run/secrets/a" },
        { "command": ["op", "read", "A"] },
        { "keychain": { "service": "svc" } },
        { "op": "op://v/i/f" },
        { "literal": "p" }
    ]);
    let full = with(
        "/credential",
        json!({ "sources": sources, "target": "bearer" }),
    );
    let mut reversed = sources.as_array().expect("sources").clone();
    reversed.reverse();
    let at = |index: usize, source: Value| {
        edited(&full, &format!("/credential/sources/{index}"), source)
    };
    let edits = [
        edited(&full, "/baseUrl", json!("https://fixed.example")),
        edited(&full, "/catalogue/url", json!("https://a.example/models")),
        at(0, json!({ "env": "OTHER_TOKEN" })),
        at(0, json!({ "file": "TOKEN" })),
        at(1, json!({ "file": "/run/secrets/b" })),
        at(2, json!({ "command": ["gpg", "read", "A"] })),
        at(2, json!({ "command": ["op", "read", "B"] })),
        at(
            2,
            json!({ "command": ["op", "read", "A"], "timeoutMs": 1000 }),
        ),
        at(3, json!({ "keychain": { "service": "other" } })),
        at(
            3,
            json!({ "keychain": { "service": "svc", "account": "me" } }),
        ),
        at(4, json!({ "op": "op://v/i/g" })),
        at(5, json!({ "literal": "q" })),
        edited(&full, "/credential/sources", Value::Array(reversed)),
        edited(&full, "/credential/target", json!("apiKey")),
    ];
    for provider in edits {
        let rig = rig(&[("a", full.clone())]);
        rig.set(|world| world.outcomes = VecDeque::from([failing("status 308", true), Ok(())]));
        rig.keeper.tick_and_wait().await;
        rig.set(|world| world.now += 1.0);
        rig.keeper.tick_and_wait().await;
        assert_eq!(rig.refreshes(), 1);
        rig.set(|world| world.providers = Ok(named(&[("a", provider.clone())])));
        rig.keeper.tick_and_wait().await;
        assert_eq!(rig.refreshes(), 2, "{provider}");
    }
}

#[tokio::test]
async fn another_account_does_not_wait_for_the_failure_of_the_one_before() {
    let rig = rig(&[("c", codex())]);
    rig.set(|world| {
        world.account = Ok(Some("first".to_owned()));
        world.outcomes = VecDeque::from([failing("refused", false), Ok(())]);
    });
    rig.keeper.tick_and_wait().await;
    rig.set(|world| world.account = Ok(Some("second".to_owned())));
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 2);
}

#[tokio::test]
async fn a_list_that_cannot_be_used_leaves_the_failure_recorded_while_it_is_waited_out() {
    let old = START - CATALOGUE_MAX_AGE_MS;
    let rows = [
        (http(), list_at(old), Some(own_digest(old))),
        (
            http(),
            list_at(START),
            Some(catalogue_settings_text("another", START)),
        ),
        (http(), list_at(START), None),
        (codex(), bound_list("account-1", SUPERVISOR), None),
    ];
    for (provider, list, digest) in rows {
        let rig = rig(&[("a", provider)]);
        rig.set(|world| {
            world.cache.insert("a".to_owned(), Ok(Some(list.clone())));
            world.digest.insert("a".to_owned(), Ok(digest));
            world.account = Ok(Some("account-2".to_owned()));
            world.outcomes = VecDeque::from([failing("server down", false)]);
        });
        rig.keeper.tick_and_wait().await;
        rig.keeper.tick_and_wait().await;
        assert_eq!(
            rig.story(),
            ["a running", "a failed: server down"],
            "{list}"
        );
        assert_eq!(rig.keeper.status("a"), Some(CatalogueRunStatus::Failed));
        assert_eq!(rig.refreshes(), 1);
    }
}

#[tokio::test]
async fn a_failure_is_forgotten_once_the_stored_list_fits_the_settings_the_provider_has_now() {
    let rig = rig(&[("a", http())]);
    rig.set(|world| world.outcomes = VecDeque::from([failing("server down", false)]));
    rig.keeper.tick_and_wait().await;
    let moved = with("/baseUrl", json!("https://moved.example"));
    rig.set(|world| {
        let digest = catalogue_settings_text(&catalogue_settings_fingerprint(&moved), START);
        world.digest.insert("a".to_owned(), Ok(Some(digest)));
        world.cache.insert("a".to_owned(), Ok(Some(list_at(START))));
        world.providers = Ok(named(&[("a", moved)]));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(
        rig.story(),
        ["a running", "a failed: server down", "a ready"]
    );
    assert_eq!(rig.keeper.status("a"), None);
    assert_eq!(rig.refreshes(), 1);
}

#[tokio::test]
async fn files_that_cannot_be_read_are_their_own_providers_failure() {
    for digest_fails in [false, true] {
        let rig = rig(&[("bad", http()), ("good", http())]);
        rig.set(|world| {
            if digest_fails {
                let list = Ok(Some(list_at(START)));
                world.cache.insert("bad".to_owned(), list);
                world.digest.insert("bad".to_owned(), eacces());
            } else {
                world.cache.insert("bad".to_owned(), eacces());
            }
        });
        rig.keeper.tick_and_wait().await;
        assert_eq!(
            rig.story(),
            [
                format!("bad failed: {UNREADABLE}"),
                "good running".to_owned(),
                "good ready".to_owned()
            ]
        );
        assert_eq!(
            rig.read(|world| world.log.clone()),
            ["catalogue files of provider bad cannot be read (EACCES)"]
        );
        assert_eq!(rig.keeper.status("bad"), Some(CatalogueRunStatus::Failed));

        // Readable again, and with nothing stored, it is refreshed.
        rig.set(|world| {
            world.cache.clear();
            world.digest.clear();
            world.providers = Ok(named(&[("bad", http())]));
        });
        rig.keeper.tick_and_wait().await;
        assert_eq!(rig.read(|world| world.refreshed.clone()), ["good", "bad"]);
        assert_eq!(rig.keeper.status("bad"), None);
    }
}

#[tokio::test]
async fn files_readable_again_bring_back_what_was_recorded_before() {
    // The failure of a refresh still waited out comes back whole.
    let rig = rig(&[("a", http())]);
    rig.set(|world| world.outcomes = VecDeque::from([failing("status 308", true)]));
    rig.keeper.tick_and_wait().await;
    rig.set(|world| {
        world.cache.insert("a".to_owned(), eacces());
    });
    rig.keeper.tick_and_wait().await;
    rig.set(|world| {
        world.cache.insert("a".to_owned(), Ok(None));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(
        rig.story(),
        [
            "a running".to_owned(),
            "a failed: status 308".to_owned(),
            format!("a failed: {UNREADABLE}"),
            "a failed: status 308".to_owned()
        ]
    );
    rig.read(|world| assert_eq!(world.published[1], world.published[3]));
    assert_eq!(rig.keeper.status("a"), Some(CatalogueRunStatus::Failed));
    assert_eq!(rig.refreshes(), 1);

    // With a current list it is ready instead, and the failure forgotten.
    rig.set(|world| {
        world.cache.insert("a".to_owned(), eacces());
    });
    rig.keeper.tick_and_wait().await;
    rig.set(|world| {
        world.cache.insert("a".to_owned(), Ok(Some(list_at(START))));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.story().last().map(String::as_str), Some("a ready"));
    assert_eq!(rig.keeper.status("a"), None);
}

#[tokio::test]
async fn a_codex_list_readable_again_is_ready_under_its_account() {
    let rig = rig(&[("c", codex())]);
    rig.set(|world| {
        world.account = Ok(Some("account-1".to_owned()));
        world.cache.insert("c".to_owned(), eacces());
    });
    rig.keeper.tick_and_wait().await;
    rig.set(|world| {
        let list = bound_list("account-1", SUPERVISOR);
        world.cache.insert("c".to_owned(), Ok(Some(list)));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(
        rig.story(),
        [format!("c failed: {UNREADABLE}"), "c ready".to_owned()]
    );
    rig.read(|world| {
        assert_eq!(world.published[1].account.as_deref(), Some("account-1"));
    });
}

#[tokio::test]
async fn a_login_that_cannot_be_read_stops_no_other_provider_and_is_tried_again() {
    let rig = rig(&[("c", codex()), ("a", http())]);
    rig.set(|world| world.account = Err("invalid login".to_owned()));
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.story(), ["c failed", "a running", "a ready"]);
    assert_eq!(
        rig.read(|world| world.log.clone()),
        ["catalogue credential for provider c failed: invalid login"]
    );
    assert_eq!(rig.keeper.status("c"), Some(CatalogueRunStatus::Failed));
    rig.set(|world| {
        world.account = Ok(None);
        world.providers = Ok(named(&[("c", codex())]));
    });
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.read(|world| world.refreshed.clone()), ["a", "c"]);
}

#[tokio::test]
async fn providers_that_cannot_be_listed_are_listed_again_at_the_next_tick() {
    let rig = rig(&[]);
    rig.set(|world| world.providers = Err("EMFILE".to_owned()));
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 0);
    assert_eq!(
        rig.read(|world| world.log.clone()),
        ["catalogue keeper could not list the providers (EMFILE)"]
    );
    rig.set(|world| world.providers = Ok(named(&[("a", http())])));
    rig.keeper.tick_and_wait().await;
    assert_eq!(rig.refreshes(), 1);
}

#[tokio::test]
async fn a_status_that_cannot_be_written_stops_no_refresh_and_leaves_none_marked_running() {
    for unwritable in [CatalogueRunStatus::Running, CatalogueRunStatus::Failed] {
        let rig = rig(&[("a", http())]);
        rig.set(|world| {
            world.unwritable = Some(unwritable);
            world.outcomes = VecDeque::from([failing("the server answered 500", false)]);
        });
        rig.keeper.tick_and_wait().await;
        assert_eq!(rig.refreshes(), 1);
        assert_eq!(rig.keeper.status("a"), Some(CatalogueRunStatus::Failed));
        let log = rig.read(|world| world.log.clone());
        assert!(
            log.iter()
                .any(|line| line.starts_with("catalogue status of provider \"a\" could not be")),
            "{log:?}"
        );
        assert!(
            log.contains(
                &"catalogue refresh for provider a failed: the server answered 500".to_owned()
            ),
            "{log:?}"
        );
    }
}
