//! Which login a request goes out on when its name selects one: the session's own, another identity's, or a provider's whose file is called `anthropic`, and how selectors and overrides reach a provider.

use std::sync::{Arc, Mutex};

use agent_shim_core::selectors::Lookup;
use agent_shim_core::stores::route_overrides::RouteOverridesRead;
use agent_shim_door::provider_route::{LocalStateFault, SelectorStateLookup};
use serde_json::{Value, json};

use crate::world::{Answered, Sent, World, Z_HAIKU, Z_SONNET, named};

const OWN_MODEL: &str = "claude-opus-5-1";
const OPUS: &str = "claude-opus-5-5";

/// Identities `me`, the session's own login under the identity id `id-me`, and `work`, another login, with a profile `plain` that names no provider.
struct People;

impl SelectorStateLookup for People {
    fn profile(&self, name: &str) -> Result<Lookup<Option<String>>, LocalStateFault> {
        Ok(if name == "plain" {
            Lookup::Found(None)
        } else {
            Lookup::Absent
        })
    }
    fn identity(&self, name: &str) -> Result<Lookup<Option<String>>, LocalStateFault> {
        Ok(if name == "me" || name == "work" {
            Lookup::Found(None)
        } else {
            Lookup::Absent
        })
    }
    fn pool(&self, _: &str) -> Result<Lookup<()>, LocalStateFault> {
        Ok(Lookup::Absent)
    }
    fn pool_pick(&self, name: &str) -> Result<Result<String, String>, LocalStateFault> {
        Ok(Err(format!("pool \"{name}\" picks nobody")))
    }
    fn same_login(
        &self,
        identity: &str,
        session_identity_id: &str,
    ) -> Result<Result<bool, String>, LocalStateFault> {
        Ok(Ok(identity == "me" && session_identity_id == "id-me"))
    }
}

/// Each account move the door asked for: the session, the identity and the model.
type Moves = Arc<Mutex<Vec<(String, String, String)>>>;

async fn world_over(global: Value) -> (World, Moves) {
    world_of(json!({ "schemaVersion": 1, "global": global })).await
}

async fn world_of(table: Value) -> (World, Moves) {
    let moves = Moves::default();
    let asked = Arc::clone(&moves);
    let world = World::with(Box::new(move |deps, _| {
        deps.selector_state = Some(Arc::new(People));
        deps.route_overrides = Some(Arc::new(move || {
            Ok(RouteOverridesRead::Table(table.clone()))
        }));
        deps.identity_name_of = Some(Arc::new(|id| Ok((id == "id-me").then(|| "me".to_owned()))));
        deps.account_moves = Some(Arc::new(move |session, to, model| {
            asked.lock().unwrap().push((session, to, model));
            Box::pin(async { Ok(true) })
        }));
    }))
    .await;
    (world, moves)
}

/// A provider file called `anthropic` that serves from the upstream, so a request it claims is seen there.
fn provider_called_anthropic(world: &World) {
    world.set_provider(
        "anthropic",
        &json!({ "displayName": "Anthropic-named", "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "named-token" }] } }),
    );
}

async fn main_loop(world: &World, model: &str, provider: Option<&str>) -> Answered {
    world
        .send(Sent {
            model,
            class: Some("main"),
            identity: Some("id-me"),
            provider,
            ..Sent::default()
        })
        .await
}

#[tokio::test]
async fn the_sessions_own_login_is_never_a_provider_called_anthropic() {
    for (model, target) in [
        ("auto/me/claude-opus-5-1", None),
        ("acct:me/claude-opus-5-1", None),
        (OPUS, Some("auto/me/claude-opus-5-1")),
        (OPUS, Some("acct:me/claude-opus-5-1")),
    ] {
        // An override moves only the main loop, so a helper's name is its own.
        let classes: &[&str] = if target.is_some() {
            &["main"]
        } else {
            &["main", "subagent"]
        };
        for &class in classes {
            let global = target.map_or_else(|| json!({}), |target| json!({ OPUS: target }));
            let (world, moves) = world_over(global).await;
            provider_called_anthropic(&world);
            let answered = world
                .send(Sent {
                    model,
                    class: Some(class),
                    identity: Some("id-me"),
                    ..Sent::default()
                })
                .await;
            let case = format!("{model} to {target:?} from {class}: {}", answered.text);
            assert_eq!(world.anthropic_models(), named(&[OWN_MODEL]), "{case}");
            assert!(world.upstream.models().is_empty(), "{case}");
            assert!(moves.lock().unwrap().is_empty(), "{case}");
        }
    }
}

#[tokio::test]
async fn a_provider_called_anthropic_claims_the_name_a_session_writes() {
    let (world, _) = world_over(json!({})).await;
    provider_called_anthropic(&world);
    let answered = main_loop(&world, "anthropic/claude-opus-5-1", None).await;
    assert_eq!(answered.status, 200, "{}", answered.text);
    assert_eq!(world.upstream.models(), named(&[OWN_MODEL]));
    assert!(world.anthropic_models().is_empty());
}

#[tokio::test]
async fn a_session_launched_on_a_provider_is_refused_its_own_login() {
    for model in ["auto/me/claude-opus-5-1", "auto/plain/claude-opus-5-1"] {
        let (world, _) = world_over(json!({})).await;
        provider_called_anthropic(&world);
        let answered = main_loop(&world, model, Some("z")).await;
        assert_eq!(answered.status, 400, "{model}: {}", answered.text);
        assert!(
            answered.message().contains("without --provider"),
            "{model}: {}",
            answered.text
        );
        assert!(world.upstream.models().is_empty(), "{model}");
        assert!(world.anthropic_models().is_empty(), "{model}");
    }
}

#[tokio::test]
async fn an_override_to_anthropic_from_a_provider_launch_needs_a_provider_of_that_name() {
    let (world, _) = world_over(json!({ OPUS: "anthropic/claude-opus-5-1" })).await;
    let refused = main_loop(&world, OPUS, Some("z")).await;
    assert_eq!(refused.status, 400, "{}", refused.text);
    assert!(
        refused.message().contains("without --provider"),
        "{}",
        refused.text
    );
    let (world, _) = world_over(json!({ OPUS: "anthropic/claude-opus-5-1" })).await;
    provider_called_anthropic(&world);
    let answered = main_loop(&world, OPUS, Some("z")).await;
    assert_eq!(answered.status, 200, "{}", answered.text);
    assert_eq!(world.upstream.models(), named(&[OWN_MODEL]));
    assert!(world.anthropic_models().is_empty());
}

#[tokio::test]
async fn a_provider_file_called_anthropic_that_cannot_be_used_does_not_claim_the_name() {
    let (world, _) = world_over(json!({ OPUS: "anthropic/claude-opus-5-1" })).await;
    std::fs::write(world.provider_file("anthropic"), "{").unwrap();
    let refused = main_loop(&world, OPUS, Some("z")).await;
    assert_eq!(refused.status, 400, "{}", refused.text);
    assert!(
        refused.message().contains("without --provider"),
        "{}",
        refused.text
    );
    assert!(world.upstream.models().is_empty());
}

#[tokio::test]
async fn a_name_on_a_provider_scoped_path_is_sent_as_it_is() {
    for provider in [None, Some("z")] {
        for model in [
            "auto/me/claude-opus-5-1",
            "acct:me/claude-opus-5-1",
            "acct:work/claude-opus-5-1",
        ] {
            let (world, moves) = world_over(json!({})).await;
            let answered = world
                .send(Sent {
                    model,
                    class: Some("main"),
                    identity: Some("id-me"),
                    provider,
                    path: Some("/providers/z/v1/messages"),
                    ..Sent::default()
                })
                .await;
            assert_eq!(answered.status, 200, "{model}: {}", answered.text);
            assert_eq!(world.upstream.models(), named(&[model]));
            assert!(moves.lock().unwrap().is_empty(), "{model}");
            assert!(world.anthropic_models().is_empty(), "{model}");
        }
    }
}

#[tokio::test]
async fn a_selector_on_another_login_asks_for_a_move_and_forwards_nothing() {
    let (world, moves) = world_over(json!({})).await;
    let answered = main_loop(&world, "auto/work/sonnet", None).await;
    assert_ne!(answered.status, 500, "{}", answered.text);
    assert_eq!(
        *moves.lock().unwrap(),
        [("s-1".to_owned(), "work".to_owned(), "sonnet".to_owned())]
    );
    assert!(world.upstream.models().is_empty());
    assert!(world.anthropic_models().is_empty());
}

#[tokio::test]
async fn a_provider_scope_covers_sessions_launched_or_last_served_there_and_no_other() {
    let (world, _) =
        world_of(json!({ "schemaVersion": 1, "providers": { "z": { "opus": "z/by-scope" } } }))
            .await;
    // Every session of a world belongs to one launch, so the session on the Anthropic route is asked first.
    for (model, provider) in [
        (OPUS, None),
        (OPUS, Some("z")),
        ("z/start", None),
        (OPUS, None),
    ] {
        main_loop(&world, model, provider).await;
    }
    assert_eq!(world.anthropic_models(), named(&[OPUS]));
    assert_eq!(
        world.upstream.models(),
        named(&["by-scope", "start", "by-scope"])
    );
}

#[tokio::test]
async fn an_overrides_target_is_not_overridden_again() {
    let (world, _) = world_over(json!({ "opus": "claude-sonnet-5-5", "sonnet": "z/never" })).await;
    main_loop(&world, OPUS, None).await;
    assert_eq!(world.anthropic_models(), named(&["claude-sonnet-5-5"]));
    assert!(world.upstream.models().is_empty());
}

#[tokio::test]
async fn a_selector_is_expanded_before_a_providers_own_model_of_that_name() {
    let (world, _) = world_over(json!({})).await;
    world.set_provider(
        "z",
        &json!({ "displayName": "Z", "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "z-token" }] }, "env": { "ANTHROPIC_DEFAULT_HAIKU_MODEL": Z_HAIKU, "ANTHROPIC_DEFAULT_SONNET_MODEL": Z_SONNET, "ANTHROPIC_MODEL": "auto/z/haiku" } }),
    );
    main_loop(&world, "auto/z/haiku", Some("z")).await;
    main_loop(&world, "z/auto/tuned", Some("z")).await;
    assert_eq!(world.upstream.models(), named(&[Z_HAIKU, "auto/tuned"]));
}

#[tokio::test]
async fn a_selector_for_a_provider_with_no_default_model_is_refused() {
    let (world, _) = world_over(json!({})).await;
    world.set_provider(
        "nodefault",
        &json!({ "displayName": "N", "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "n" }] } }),
    );
    let refused = main_loop(&world, "auto/nodefault", None).await;
    assert_eq!(refused.status, 400, "{}", refused.text);
    assert!(
        refused.message().contains("has no default model"),
        "{}",
        refused.text
    );
    assert!(world.upstream.models().is_empty());
    let helper = Sent {
        model: "claude-haiku-4-5",
        class: Some("auxiliary"),
        ..Sent::default()
    };
    world.send(helper).await;
    assert_eq!(world.anthropic_models(), named(&["claude-haiku-4-5"]));
}
