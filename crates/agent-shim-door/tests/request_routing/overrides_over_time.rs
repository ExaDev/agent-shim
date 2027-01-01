//! Where a session's requests go as its overrides come, change and go: an override moves the main loop only while it covers what is asked for, and the route the session itself chose is the one it returns to.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::stores::route_overrides::RouteOverridesRead;
use serde_json::{Value, json};

use crate::world::{Sent, World, Z_HAIKU, Z_OPUS, Z_SONNET};

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const HAIKU: &str = "claude-haiku-5-5";

/// A door whose overrides are a table a test changes, counting each read of it.
struct Door {
    world: World,
    table: Arc<Mutex<Value>>,
    reads: Arc<AtomicUsize>,
}

impl Door {
    async fn over(table: Value) -> Self {
        let held = Arc::new(Mutex::new(table));
        let reads = Arc::new(AtomicUsize::new(0));
        let (read, counted) = (Arc::clone(&held), Arc::clone(&reads));
        let world = World::with(Box::new(move |deps, _| {
            deps.identity_name_of =
                Some(Arc::new(|id| Ok((id == "id-me").then(|| "me".to_owned()))));
            deps.route_overrides = Some(Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(RouteOverridesRead::Table(read.lock().unwrap().clone()))
            }));
        }))
        .await;
        Self {
            world,
            table: held,
            reads,
        }
    }

    fn set(&self, table: Value) {
        *self.table.lock().unwrap() = table;
    }

    /// Asks for `model` as `class` and answers who served it and under which name: provider `z` or the session's own login.
    async fn ask(&self, model: &str, class: &str, provider: Option<&str>) -> String {
        let upstream = self.world.upstream.models().len();
        let own = self.world.anthropic_models().len();
        let answered = self
            .world
            .send(Sent {
                model,
                class: Some(class),
                provider,
                identity: Some("id-me"),
                ..Sent::default()
            })
            .await;
        let served = |by: &str, models: &[Option<String>]| {
            (models.iter().flatten())
                .map(|model| format!("{by} {model}"))
                .collect::<Vec<_>>()
        };
        let mut went = served("z", &self.world.upstream.models()[upstream..]);
        went.extend(served("own", &self.world.anthropic_models()[own..]));
        assert_eq!(went.len(), 1, "{model}: {went:?} {}", answered.text);
        went.remove(0)
    }

    async fn main(&self, model: &str) -> String {
        self.ask(model, "main", None).await
    }

    async fn helper(&self, model: &str) -> String {
        self.ask(model, "auxiliary", None).await
    }
}

fn global(entries: &Value) -> Value {
    json!({ "schemaVersion": 1, "global": entries })
}

fn none() -> Value {
    json!({ "schemaVersion": 1 })
}

fn own(model: &str) -> String {
    format!("own {model}")
}

fn on_z(model: &str) -> String {
    format!("z {model}")
}

#[tokio::test]
async fn a_session_goes_home_with_its_helpers_once_its_override_is_removed() {
    let door = Door::over(global(&json!({ "opus": "z/glm-9" }))).await;
    assert_eq!(door.main(OPUS).await, on_z("glm-9"));
    assert_eq!(door.helper(HAIKU).await, on_z(Z_HAIKU));
    door.set(none());
    assert_eq!(door.main(OPUS).await, own(OPUS));
    assert_eq!(door.helper(HAIKU).await, own(HAIKU));
}

#[tokio::test]
async fn a_changed_target_is_followed_at_the_next_request() {
    let door = Door::over(global(&json!({ "opus": "z/first" }))).await;
    assert_eq!(door.main(OPUS).await, on_z("first"));
    door.set(global(&json!({ "opus": "anthropic/claude-opus-5-1" })));
    assert_eq!(door.main(OPUS).await, own("claude-opus-5-1"));
    door.set(global(&json!({ "sonnet": "z/other" })));
    assert_eq!(door.main(OPUS).await, own(OPUS));
}

#[tokio::test]
async fn a_session_the_person_moved_to_a_provider_stays_there() {
    let unrelated = global(&json!({ "sonnet": "z/unrelated" }));
    let door = Door::over(unrelated.clone()).await;
    assert_eq!(door.main("z/chosen").await, on_z("chosen"));
    door.set(none());
    assert_eq!(door.main(OPUS).await, on_z(Z_OPUS));

    // An override takes it elsewhere only for as long as it stands.
    for (target, served) in [
        ("z/glm-9", on_z("glm-9")),
        ("anthropic/claude-opus-5-1", own("claude-opus-5-1")),
    ] {
        let door = Door::over(unrelated.clone()).await;
        assert_eq!(door.main("z/chosen").await, on_z("chosen"));
        door.set(global(&json!({ "opus": target })));
        assert_eq!(door.main(OPUS).await, served);
        door.set(none());
        assert_eq!(door.main(OPUS).await, on_z(Z_OPUS), "after {target}");
    }
}

#[tokio::test]
async fn a_session_stays_where_its_override_took_it_while_it_asks_for_no_claude_name() {
    let door = Door::over(global(&json!({ "opus": "z/glm-9" }))).await;
    assert_eq!(door.main(OPUS).await, on_z("glm-9"));
    door.set(none());
    assert_eq!(door.main("glm-typo").await, on_z("glm-typo"));
}

#[tokio::test]
async fn a_provider_scope_is_of_the_route_the_session_chose_and_not_the_one_an_override_made() {
    let both = json!({
        "schemaVersion": 1,
        "global": { "opus": "z/glm-9" },
        "providers": { "z": { "opus": "anthropic/claude-opus-5-1" } },
    });
    let door = Door::over(both).await;
    for _ in 0..3 {
        assert_eq!(door.main(OPUS).await, on_z("glm-9"));
    }

    let by_scope = json!({
        "schemaVersion": 1,
        "global": { "opus": "anthropic/claude-opus-5-1" },
        "providers": { "z": { "opus": "z/by-scope" } },
    });
    let moved = Door::over(by_scope.clone()).await;
    assert_eq!(moved.main("z/chosen").await, on_z("chosen"));
    assert_eq!(moved.main(OPUS).await, on_z("by-scope"));
    let launched = Door::over(by_scope).await;
    let served = launched.ask(OPUS, "main", Some("z")).await;
    assert_eq!(served, on_z("by-scope"));
}

#[tokio::test]
async fn a_narrower_scope_outranks_a_wider_one_whichever_names_the_model_exactly() {
    let scopes: [(&str, Option<&str>); 4] = [
        ("sessions", Some(crate::world::SESSION)),
        ("identities", Some("me")),
        ("providers", Some("z")),
        ("global", None),
    ];
    for (at, higher) in scopes.iter().enumerate() {
        for lower in &scopes[at + 1..] {
            for higher_key in [OPUS, "opus"] {
                for lower_key in [OPUS, "opus"] {
                    let mut table = none();
                    for ((scope, name), key, target) in [
                        (lower, lower_key, "z/lower"),
                        (higher, higher_key, "z/higher"),
                    ] {
                        let entries = json!({ key: target });
                        table[*scope] = match name {
                            Some(name) => json!({ *name: entries }),
                            None => entries,
                        };
                    }
                    let door = Door::over(table.clone()).await;
                    // Launched on the provider, so that its scope covers the session.
                    let served = door.ask(OPUS, "main", Some("z")).await;
                    assert_eq!(served, on_z("higher"), "{table}");
                }
            }
        }
    }
    let door = Door::over(global(&json!({ "opus": "z/class", OPUS: "z/exact" }))).await;
    assert_eq!(door.main(OPUS).await, on_z("exact"));
}

#[tokio::test]
async fn the_overrides_are_read_only_for_a_main_loop_that_asks_for_a_claude_name() {
    let door = Door::over(global(&json!({ "haiku": "z/never" }))).await;
    assert_eq!(door.helper(HAIKU).await, own(HAIKU));
    assert_eq!(door.main("z/glm-9").await, on_z("glm-9"));
    door.world
        .send(Sent {
            raw: Some(bytes::Bytes::new()),
            method: Some(http::Method::GET),
            path: Some("/v1/messages/batches"),
            ..Sent::default()
        })
        .await;
    assert_eq!(door.reads.load(Ordering::SeqCst), 0);

    door.set(global(&json!({ "sonnet": "auto/provider:z/sonnet" })));
    assert_eq!(door.main(SONNET).await, on_z(Z_SONNET));
    assert!(door.reads.load(Ordering::SeqCst) > 0);
}
