//! Setting a route override accepts exactly the targets the door routes, each read from the same configuration files.

use std::path::Path;
use std::sync::Arc;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::route_overrides::RouteOverrideScope;
use agent_shim_door::provider_route::DoorConfigFs;
use agent_shim_door::route_targets::{SetOverrideError, TargetSources, set_route_override};
use agent_shim_door::selector_state::ConfigSelectorState;
use agent_shim_door::state::RealDoorFs;
use serde_json::{Value, json};

use crate::world::{Sent, World};

const TARGETS: [&str; 35] = [
    "auto/z",
    "auto/z/sonnet",
    "auto/z/glm-9",
    "auto/provider:z/opus",
    "auto/r",
    "auto/r/opus",
    "auto/bad",
    "auto/nothing",
    "auto/sonnet",
    "auto/Opus",
    "auto/zprof/sonnet",
    "auto/plain",
    "auto/plain/sonnet",
    "auto/plain/claude-opus-5-1",
    "auto/me",
    "auto/me/opus",
    "auto/me/claude-opus-5-1",
    "auto/work",
    "auto/work/sonnet",
    "auto/subs/sonnet",
    "auto/pool:subs",
    "auto/family:glm/sonnet",
    "auto/family:glm",
    "auto//x",
    "auto/z/",
    "z/glm-9",
    "z/",
    "anthropic/",
    "auto/provider:auto/x",
    "anthropic/claude-opus-5-1",
    "acct:work/opus",
    "acct:work/",
    "acct:me/opus",
    "acct:me/",
    "acct:nobody/opus",
];

fn write(path: impl AsRef<Path>, content: &Value) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().expect("a parent")).unwrap();
    std::fs::write(path, content.to_string()).unwrap();
}

/// Identities `me` (the session's own, under the id `id-me`) and `work`, a pool `subs` of `work`, and a profile on provider `z` beside one on none.
fn configure(paths: &LayoutPaths) {
    for (id, name) in [("id-me", "me"), ("id-work", "work")] {
        let directory = Path::new(&paths.identities_dir).join(id);
        write(directory.join("identity.json"), &json!({ "name": name }));
    }
    let profiles = Path::new(&paths.config_profiles_dir);
    write(
        profiles.join("zprof.json"),
        &json!({ "launch": { "provider": "z" } }),
    );
    write(profiles.join("plain.json"), &json!({}));
    write(
        &paths.global_config_file,
        &json!({ "pools": { "subs": { "identities": ["work"] } } }),
    );
}

#[tokio::test]
async fn an_override_can_be_set_to_exactly_the_targets_the_door_routes() {
    let world = World::with(Box::new(|deps, paths| {
        configure(paths);
        deps.selector_state = Some(Arc::new(ConfigSelectorState {
            fs: Arc::new(DoorConfigFs(Arc::new(RealDoorFs))),
            paths: paths.clone(),
            now_ms: Arc::new(|| 0.0),
            home: "/home".to_owned(),
        }));
    }))
    .await;
    world.set_provider("bad", &json!({ "displayName": 5 }));
    // Reached only as `auto/provider:auto/<model>`, so a selector that is refused is not refused for naming no provider.
    world.set_provider(
        "auto",
        &json!({ "displayName": "Auto", "baseUrl": "http://127.0.0.1:9", "credential": { "sources": [{ "literal": "t" }] } }),
    );
    let ask = |model| {
        world.send(Sent {
            model,
            class: Some("auxiliary"),
            identity: Some("id-me"),
            ..Sent::default()
        })
    };
    // A session that has sent a request of each tier has an id for each class on the Anthropic route.
    for model in [
        "claude-fable-5-1",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
    ] {
        ask(model).await;
    }
    let mut disagreements = Vec::new();
    let mut accepted = 0;
    for target in TARGETS {
        let before = world.anthropic_models().len();
        let answered = ask(target).await;
        // A session with no supervisor is told the relaunch to run, which is that target routed.
        let relaunch = answered.text.contains("--resume");
        // A name handed to the Anthropic route as it came is one no route serves.
        let unserved = world.anthropic_models()[before..]
            .iter()
            .any(|model| model.as_deref() == Some(target));
        let door_refuses = (answered.status == 400 && !relaunch) || unserved;
        let sources = TargetSources {
            fs: Arc::new(RealDoorFs),
            paths: world.paths.clone(),
            now_ms: Arc::new(|| 0.0),
            home: "/home".to_owned(),
            offered: Vec::new(),
        };
        let set = set_route_override(
            sources,
            &RouteOverrideScope::Global,
            "opus",
            target,
            1,
            "token",
        );
        let refusal = match set {
            Ok(_) => None,
            Err(SetOverrideError::Refused(message)) => Some(message),
            Err(SetOverrideError::Store(error)) => panic!("{target}: {error}"),
        };
        accepted += usize::from(refusal.is_none());
        if door_refuses != refusal.is_some() {
            disagreements.push(format!(
                "{target}: the door answered {} {}, and setting it {refusal:?}",
                answered.status, answered.text
            ));
        }
    }
    assert!(disagreements.is_empty(), "{disagreements:#?}");
    assert!(accepted > 0 && accepted < TARGETS.len());
}
