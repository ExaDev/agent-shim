//! Which provider and model a name selects, on any session, and what a provider's server is sent: bare provider names, `provider/model`, the model `auto`, server tools and bodies that cannot be rewritten.

use std::path::Path;
use std::sync::{Arc, Mutex};

use agent_shim_core::launcher_core::catalogue::catalogue_settings_fingerprint;
use agent_shim_net::connect::ConnectLimits;
use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};

use crate::world::{Seen, Sent, World, json_answer, lines_saying, named};

/// Bytes that push a body's model field past the head the first scan reads.
const PAD_PAST_HEAD_BYTES: usize = 300_000;

fn http(world: &World, extra: &Value) -> Value {
    let mut definition = json!({ "displayName": "Stand-in", "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "stand-in-token" }] } });
    let (Some(members), Some(extra)) = (definition.as_object_mut(), extra.as_object()) else {
        panic!("both are objects");
    };
    members.extend(extra.clone());
    definition
}

fn tier(world: &World, variable: &str, model: &str) -> Value {
    http(world, &json!({ "env": { variable: model } }))
}

/// How a stand-in server fails.
#[derive(Clone, Copy, PartialEq)]
enum Fails {
    No,
    Overflow,
    Missing,
}

/// A server that serves one model at a time, lists it, and answers any other as unknown.
#[derive(Clone)]
struct OneModel(Arc<Mutex<(Option<String>, Fails)>>);

impl OneModel {
    fn on(world: &World, model: &str) -> Self {
        let state = Self(Arc::new(Mutex::new((Some(model.to_owned()), Fails::No))));
        let answers = state.clone();
        world.upstream.answers(move |seen| {
            let (served, fails) = answers.0.lock().unwrap().clone();
            let unknown = |model: &str| {
                json_answer(404, &json!({ "type": "error", "error": { "type": "not_found_error", "message": format!("The model `{model}` does not exist.") } }))
            };
            if seen.method == Method::GET {
                let listed: Vec<Value> = served.iter().map(|id| json!({ "id": id })).collect();
                return json_answer(200, &json!({ "data": listed }));
            }
            match fails {
                Fails::Overflow => return json_answer(400, &json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "This model's maximum context length is 100 tokens, however you requested 200 tokens" } })),
                Fails::Missing => return unknown("anything"),
                Fails::No => {}
            }
            let body: Value = serde_json::from_str(&seen.body).unwrap_or(Value::Null);
            if let Some(tools) = body.get("tools").and_then(Value::as_array)
                && let Some(at) = tools.iter().position(|tool| tool.get("input_schema").is_none())
            {
                return json_answer(400, &json!({ "type": "error", "error": { "type": "invalid_request_error", "message": format!("body.tools.{at}.input_schema: Field required") } }));
            }
            if seen.model() == served {
                json_answer(200, &json!({ "ok": true }))
            } else {
                unknown(seen.model().as_deref().unwrap_or("undefined"))
            }
        });
        state
    }

    fn serve(&self, model: Option<&str>) {
        self.0.lock().unwrap().0 = model.map(str::to_owned);
    }

    fn fail(&self, fails: Fails) {
        self.0.lock().unwrap().1 = fails;
    }
}

fn lists(world: &World) -> usize {
    let seen = world.upstream.seen.lock().unwrap();
    seen.iter()
        .filter(|seen| seen.method == Method::GET)
        .count()
}

fn posts(world: &World) -> Vec<Seen> {
    let seen = world.upstream.seen.lock().unwrap();
    seen.iter()
        .filter(|seen| seen.method == Method::POST)
        .cloned()
        .collect()
}

fn ask(model: &str) -> Sent<'_> {
    Sent {
        model,
        ..Sent::default()
    }
}

fn raw<'a>(path: Option<&'a str>, body: String) -> Sent<'a> {
    Sent {
        path,
        raw: Some(Bytes::from(body)),
        ..Sent::default()
    }
}

/// Stores a catalogue for `name` as one fetched under the settings its file has now.
fn store_catalogue(world: &World, name: &str, definition: &Value, models: &[&str]) {
    let directory = Path::new(&world.paths.catalogue_dir);
    std::fs::create_dir_all(directory.join("settings")).unwrap();
    let fetched_at = 1_000;
    let listed: Vec<Value> = models.iter().map(|id| json!({ "id": id })).collect();
    std::fs::write(
        directory.join(format!("{name}.json")),
        json!({ "fetchedAt": fetched_at, "url": "http://127.0.0.1/v1/models", "models": listed })
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        directory.join("settings").join(format!("{name}.json")),
        json!({ "settings": catalogue_settings_fingerprint(definition), "fetchedAt": fetched_at })
            .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn a_bare_name_takes_the_first_main_tier_the_provider_names() {
    let world = World::start().await;
    for (env, chosen) in [
        (
            json!({ "ANTHROPIC_DEFAULT_SONNET_MODEL": "tier-model", "ANTHROPIC_DEFAULT_OPUS_MODEL": "other" }),
            "tier-model",
        ),
        (
            json!({ "ANTHROPIC_DEFAULT_OPUS_MODEL": "opus-model", "ANTHROPIC_DEFAULT_HAIKU_MODEL": "haiku-model" }),
            "opus-model",
        ),
        (
            json!({ "ANTHROPIC_DEFAULT_HAIKU_MODEL": "haiku-model" }),
            "haiku-model",
        ),
    ] {
        world.set_provider("spark", &http(&world, &json!({ "env": env })));
        world.upstream.seen.lock().unwrap().clear();
        assert_eq!(world.send(ask("spark")).await.status, 200);
        assert_eq!(world.upstream.models(), named(&[chosen]));
    }
}

#[tokio::test]
async fn a_bare_name_with_no_tier_takes_the_first_stored_model_that_is_not_auto() {
    let world = World::start().await;
    let catalogue = json!({ "catalogue": { "tier": "opus" } });
    for (stored, chosen) in [
        (&["qwen3.8-27b", "second"][..], "qwen3.8-27b"),
        (&["auto", "second"][..], "second"),
    ] {
        let definition = http(&world, &catalogue);
        world.set_provider("spark", &definition);
        store_catalogue(&world, "spark", &definition, stored);
        world.upstream.seen.lock().unwrap().clear();
        world.send(ask("spark")).await;
        assert_eq!(world.upstream.models(), named(&[chosen]));
        assert_eq!(lists(&world), 0);
    }
    // The tier the file names comes before anything stored.
    let named_tier = http(
        &world,
        &json!({ "catalogue": { "tier": "opus" }, "env": { "ANTHROPIC_DEFAULT_SONNET_MODEL": "tier-model" } }),
    );
    world.set_provider("spark", &named_tier);
    store_catalogue(&world, "spark", &named_tier, &["catalogue-first"]);
    world.upstream.seen.lock().unwrap().clear();
    world.send(ask("spark")).await;
    assert_eq!(world.upstream.models(), named(&["tier-model"]));
}

#[tokio::test]
async fn a_bare_codex_name_takes_the_model_its_file_names_or_the_shipped_one() {
    let world = World::start().await;
    assert_eq!(world.send(ask("cx")).await.status, 200);
    world.set_provider(
        "cx",
        &json!({ "kind": "codex", "displayName": "Codex", "credential": { "sources": [{ "literal": "placeholder" }] }, "codex": { "defaultModel": "gpt-test" } }),
    );
    world.send(ask("cx")).await;
    assert_eq!(world.codex_models(), named(&["gpt-5.6-sol", "gpt-test"]));
}

#[tokio::test]
async fn a_name_with_no_model_to_take_is_refused_naming_the_provider() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let refused = world.send(ask("spark")).await;
    assert_eq!(refused.status, 400);
    assert!(
        refused.message().starts_with("provider \"spark\" has no default model: give its env ANTHROPIC_DEFAULT_SONNET_MODEL, or opt it into a catalogue"),
        "{}",
        refused.text
    );
    let router = world.send(ask("r")).await;
    assert_eq!(router.status, 400);
    assert!(
        router
            .message()
            .contains("provider \"r\" is a router and has no default model")
    );
    for variable in ["[1m]", "   ", " [1M]"] {
        world.set_provider(
            "spark",
            &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", variable),
        );
        let invalid = world.send(ask("spark")).await;
        assert_eq!(invalid.status, 400, "{variable:?}");
        assert!(
            invalid
                .message()
                .contains("provider \"spark\" cannot be used because its file is invalid"),
            "{}",
            invalid.text
        );
    }
    assert_eq!((posts(&world).len(), lists(&world)), (0, 0));
}

#[tokio::test]
async fn an_encoded_messages_body_is_refused_before_any_scan() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    for encoding in ["gzip", "identity, zstd"] {
        let refused = world
            .send(Sent {
                model: "spark/auto",
                headers: &[("content-encoding", encoding)],
                ..Sent::default()
            })
            .await;
        assert_eq!(refused.status, 415, "{encoding}");
        assert!(
            refused.message().contains("Content-Encoding"),
            "{}",
            refused.text
        );
    }
    assert_eq!(world.upstream.paths(), Vec::<String>::new());
    let _ = OneModel::on(&world, "served");
    let identity = Sent {
        model: "spark/auto",
        headers: &[("content-encoding", "Identity")],
        ..Sent::default()
    };
    assert_eq!(world.send(identity).await.status, 200);
    let file = Sent {
        model: "spark/auto",
        path: Some("/providers/spark/v1/files"),
        headers: &[("content-encoding", "gzip")],
        ..Sent::default()
    };
    assert_ne!(world.send(file).await.status, 415);
}

#[tokio::test]
async fn a_batch_naming_a_provider_is_forwarded_as_it_came() {
    let world = World::start().await;
    world.set_provider(
        "spark",
        &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", "m"),
    );
    let batch = |path| Sent {
        model: "spark",
        path: Some(path),
        ..Sent::default()
    };
    world.send(batch("/v1/messages/batches")).await;
    assert_eq!(world.anthropic_models(), named(&["spark"]));
    world.send(batch("/providers/z/v1/messages/batches")).await;
    assert_eq!(world.upstream.models(), named(&["spark"]));
    assert_eq!(world.upstream.paths(), ["/v1/messages/batches"]);
}

#[tokio::test]
async fn a_name_on_one_providers_path_leaves_that_provider_and_its_prefix() {
    let world = World::start().await;
    world.set_provider(
        "spark",
        &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", "spark-main"),
    );
    let answered = world
        .send(Sent {
            model: "spark",
            path: Some("/providers/z/v1/messages?beta=true"),
            ..Sent::default()
        })
        .await;
    assert_eq!(answered.status, 200);
    let seen = posts(&world);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/messages?beta=true");
    assert_eq!(seen[0].model().as_deref(), Some("spark-main"));
    assert_eq!(seen[0].headers["authorization"], "Bearer stand-in-token");
    // From a session launched on another provider too.
    world
        .send(Sent {
            model: "spark",
            provider: Some("z"),
            ..Sent::default()
        })
        .await;
    assert_eq!(posts(&world)[1].model().as_deref(), Some("spark-main"));
}

#[tokio::test]
async fn a_providers_name_is_the_one_spelling_its_file_has() {
    let world = World::start().await;
    world.set_provider(
        "spark",
        &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", "m"),
    );
    // On a file system that ignores case the other spelling opens the same file, so it is the directory's listing that decides.
    for model in ["Spark", "Spark/chosen", "claude-sonnet-5-5"] {
        world.send(ask(model)).await;
    }
    assert_eq!(
        world.anthropic_models(),
        named(&["Spark", "Spark/chosen", "claude-sonnet-5-5"])
    );
    let scoped = Sent {
        model: "claude-sonnet-5-5",
        path: Some("/providers/Spark/v1/messages"),
        ..Sent::default()
    };
    let refused = world.send(scoped).await;
    assert_eq!(
        (refused.status, refused.message().as_str()),
        (404, "no provider named \"Spark\"")
    );
    let session = Sent {
        model: "claude-sonnet-5-5",
        provider: Some("Spark"),
        ..Sent::default()
    };
    assert_eq!(world.send(session).await.status, 404);
    assert_eq!(posts(&world).len(), 0);
}

#[tokio::test]
async fn a_name_another_source_gives_a_model_is_not_a_providers() {
    let world = World::with(Box::new(|deps, _| {
        deps.models_for = Some(Arc::new(|_| {
            Ok(Some(
                json!({ "virtual": { "spark": { "mode": "ordered", "members": ["z/glm-5.3"] } } }),
            ))
        }));
        deps.targets = Some(Arc::new(|| Ok(vec!["z/offered".to_owned()])));
    }))
    .await;
    for name in ["spark", "offered", "auto", "sonnet", "opus"] {
        world.set_provider(
            name,
            &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", "taken"),
        );
    }
    // A virtual model wins over the provider of its name.
    world.send(ask("spark")).await;
    // The session's own provider keeps a name it offers or maps a tier to.
    world.set_provider(
        "z",
        &http(&world, &json!({ "env": { "ANTHROPIC_DEFAULT_SONNET_MODEL": "mapped", "ANTHROPIC_MODEL": "sonnet" } })),
    );
    for model in ["offered", "sonnet", "opus"] {
        world
            .send(Sent {
                model,
                provider: Some("z"),
                ..Sent::default()
            })
            .await;
    }
    assert_eq!(
        world.upstream.models(),
        named(&["glm-5.3", "offered", "sonnet", "opus"])
    );
}

#[tokio::test]
async fn a_bare_tier_or_auto_follows_the_sessions_route_whatever_providers_are_called() {
    let world = World::start().await;
    for name in ["auto", "sonnet", "opus"] {
        world.set_provider(
            name,
            &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", "taken"),
        );
    }
    for model in ["auto", "opus", "sonnet"] {
        world.send(ask(model)).await;
    }
    assert_eq!(world.anthropic_models(), named(&["auto", "opus", "sonnet"]));
}

#[tokio::test]
async fn a_rewrite_of_a_body_that_names_its_model_twice_is_refused_in_every_spelling() {
    let world = World::start().await;
    world.set_provider(
        "spark",
        &tier(&world, "ANTHROPIC_DEFAULT_SONNET_MODEL", "tier-model"),
    );
    let matches = json!({ "kind": "textCompare", "op": "matches", "left": { "kind": "reference", "key": "request.model" }, "right": { "kind": "textLiteral", "value": ".*sonnet.*" } });
    world.set_provider(
        "main",
        &http(
            &world,
            &json!({ "routes": [{ "when": matches, "provider": "z", "model": "rewritten" }] }),
        ),
    );
    for (path, name) in [
        (None, "spark"),
        (None, "spark/chosen"),
        (None, "spark/auto"),
        (None, "spark\\/auto"),
        (None, "\\u0073park/auto"),
        (None, "spark/\\u0061uto"),
        (Some("/providers/main/v1/messages"), "claude-sonnet-4-5"),
        (Some("/providers/spark/v1/messages"), "auto"),
    ] {
        let body = format!(
            "{{\"model\":\"{name}\",\"model\":\"other\",\"max_tokens\":16,\"messages\":[]}}"
        );
        let refused = world.send(raw(path, body)).await;
        assert_eq!(refused.status, 400, "{name}: {}", refused.text);
        assert!(
            refused.text.contains("more than one top-level model field"),
            "{name}: {}",
            refused.text
        );
    }
    assert_eq!(posts(&world).len(), 0);
}

#[tokio::test]
async fn auto_is_the_model_the_server_serves_in_every_spelling_and_follows_a_swap() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let server = OneModel::on(&world, "model-one");
    for spelled in [
        "spark/auto",
        "spark\\/auto",
        "\\u0073park/auto",
        "spark/\\u0061uto",
    ] {
        let body = format!("{{\"model\":\"{spelled}\",\"max_tokens\":16,\"messages\":[]}}");
        assert_eq!(world.send(raw(None, body)).await.status, 200, "{spelled}");
    }
    assert_eq!(world.upstream.models(), named(&["model-one"; 4]));
    assert_eq!(lists(&world), 1);
    server.serve(Some("model-two"));
    world.upstream.seen.lock().unwrap().clear();
    assert_eq!(world.send(ask("spark/auto")).await.status, 200);
    assert_eq!(world.upstream.models(), named(&["model-one", "model-two"]));
    assert_eq!(
        lines_saying(&world.logged(), "\"model-one\" as an unknown model").len(),
        1
    );
}

#[tokio::test]
async fn the_list_auto_reads_is_asked_for_once_when_the_first_address_gives_it() {
    let world = World::start().await;
    let base = format!("{}/base", world.base_url());
    world.set_provider("spark", &http(&world, &json!({ "baseUrl": base })));
    let _server = OneModel::on(&world, "model-one");
    assert_eq!(world.send(ask("spark/auto")).await.status, 200);
    assert_eq!(
        world.upstream.paths(),
        ["/base/v1/models", "/base/v1/messages"]
    );
}

#[tokio::test]
async fn a_refusal_that_is_not_an_unknown_model_is_neither_refreshed_nor_retried() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let server = OneModel::on(&world, "model-one");
    world.send(ask("spark/auto")).await;
    server.serve(Some("model-two"));
    server.fail(Fails::Overflow);
    assert_eq!(world.send(ask("spark/auto")).await.status, 400);
    assert_eq!(world.upstream.models(), named(&["model-one", "model-one"]));
    assert_eq!(lists(&world), 1);
}

#[tokio::test]
async fn an_unknown_model_is_retried_once_and_only_under_another_name() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let server = OneModel::on(&world, "model-one");
    world.send(ask("spark/auto")).await;
    server.fail(Fails::Missing);
    // The refreshed list names the model that was refused.
    assert_eq!(world.send(ask("spark/auto")).await.status, 404);
    assert_eq!(world.upstream.models(), named(&["model-one", "model-one"]));
    assert_eq!(lists(&world), 2);
    // It names another, whose retry is refused too.
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let server = OneModel::on(&world, "model-one");
    world.send(ask("spark/auto")).await;
    server.fail(Fails::Missing);
    server.serve(Some("model-two"));
    world.upstream.seen.lock().unwrap().clear();
    assert_eq!(world.send(ask("spark/auto")).await.status, 404);
    assert_eq!(world.upstream.models(), named(&["model-one", "model-two"]));
    // It names none at all.
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let server = OneModel::on(&world, "model-one");
    world.send(ask("spark/auto")).await;
    server.serve(None);
    let refused = world.send(ask("spark/auto")).await;
    assert_eq!(refused.status, 404);
    assert!(refused.text.contains("does not exist"));
}

#[tokio::test]
async fn auto_with_no_credential_to_read_the_list_is_the_doors_own_502() {
    let world = World::start().await;
    world.set_provider(
        "spark",
        &http(
            &world,
            &json!({ "credential": { "sources": [{ "env": "SPARK_TOKEN_NOT_SET" }] } }),
        ),
    );
    let answered = world.send(ask("spark/auto")).await;
    assert_eq!(answered.status, 502);
    assert!(
        answered.message().contains("the model \"auto\" follows the model provider \"spark\"'s server serves, but its live model list could not be read because the provider's credential did not resolve"),
        "{}",
        answered.text
    );
    assert_eq!(world.upstream.paths(), Vec::<String>::new());
}

#[tokio::test]
async fn only_the_model_value_changes_wherever_the_field_sits() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let _server = OneModel::on(&world, "served-now");
    let scoped = Some("/providers/spark/v1/messages");
    let body = r#"{ "big":12345678901234567890,"f":1.0,"s":"a\u00e9 \"model\":\"auto\"","nested":{"model":"auto"},  "model" : "auto" ,"messages":[]}"#;
    assert_eq!(world.send(raw(scoped, body.to_owned())).await.status, 200);
    assert_eq!(
        posts(&world)[0].body,
        body.replace("\"model\" : \"auto\"", "\"model\" : \"served-now\"")
    );
    let padded = |model: &str| {
        format!(
            "{{\"pad\":\"{}\",\"model\":\"{model}\",\"max_tokens\":16,\"messages\":[]}}",
            "x".repeat(PAD_PAST_HEAD_BYTES)
        )
    };
    assert_eq!(world.send(raw(scoped, padded("auto"))).await.status, 200);
    assert_eq!(posts(&world)[1].model().as_deref(), Some("served-now"));
    world.send(raw(scoped, padded("other-model"))).await;
    assert_eq!(posts(&world)[2].body, padded("other-model"));
}

fn tools() -> Value {
    json!([{ "name": "Bash", "description": "run", "input_schema": { "type": "object", "properties": {} } }, { "type": "web_search_20250305", "name": "web_search" }])
}

fn with_tools(tools: &Value, choice: Option<Value>) -> String {
    let mut body = json!({ "model": "m", "max_tokens": 16, "messages": [], "tools": tools });
    if let Some(choice) = choice {
        body["tool_choice"] = choice;
    }
    body.to_string()
}

#[tokio::test]
async fn server_tools_go_to_the_provider_untouched_unless_it_says_drop() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({})));
    let _server = OneModel::on(&world, "m");
    let body = with_tools(&tools(), None);
    let answered = world
        .send(raw(Some("/providers/spark/v1/messages"), body.clone()))
        .await;
    assert_eq!(answered.status, 400);
    assert_eq!(posts(&world)[0].body, body);
}

#[tokio::test]
async fn dropped_server_tools_leave_the_clients_tools_and_no_choice_of_a_dropped_one() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({ "serverTools": "drop" })));
    let _server = OneModel::on(&world, "m");
    let scoped = Some("/providers/spark/v1/messages");
    let both = tools();
    let bash = json!([both[0]]);
    for (sent, choice, kept_tools, kept_choice) in [
        (both.clone(), None, Some(bash.clone()), None),
        (both.clone(), None, Some(bash.clone()), None),
        (
            json!([both[1]]),
            Some(json!({ "type": "auto" })),
            None,
            None,
        ),
        (
            both.clone(),
            Some(json!({ "type": "tool", "name": "web_search" })),
            Some(bash.clone()),
            None,
        ),
        (
            both.clone(),
            Some(json!({ "type": "tool", "name": "Bash" })),
            Some(bash.clone()),
            Some(json!({ "type": "tool", "name": "Bash" })),
        ),
        (
            both.clone(),
            Some(json!({ "type": "any" })),
            Some(bash.clone()),
            Some(json!({ "type": "any" })),
        ),
    ] {
        world.upstream.seen.lock().unwrap().clear();
        assert_eq!(
            world
                .send(raw(scoped, with_tools(&sent, choice)))
                .await
                .status,
            200
        );
        let received: Value = serde_json::from_str(&posts(&world)[0].body).unwrap();
        assert_eq!(received.get("tools"), kept_tools.as_ref());
        assert_eq!(received.get("tool_choice"), kept_choice.as_ref());
    }
    assert_eq!(lines_saying(&world.logged(), "web_search").len(), 1);
    // A body with no server tool is not touched, spacing included.
    let plain = format!(
        "{{\"model\":\"m\",   \"max_tokens\":16,\"tools\":[{}],\"messages\":[]}}",
        both[0]
    );
    world.upstream.seen.lock().unwrap().clear();
    assert_eq!(world.send(raw(scoped, plain.clone())).await.status, 200);
    assert_eq!(posts(&world)[0].body, plain);
}

#[tokio::test]
async fn dropped_tools_are_logged_once_for_each_session_the_door_can_hold() {
    let world = World::start().await;
    world.set_provider("spark", &http(&world, &json!({ "serverTools": "drop" })));
    let _server = OneModel::on(&world, "m");
    let held = ConnectLimits::production().max_tunnels;
    let dropped = |world: &World| {
        world
            .logged()
            .iter()
            .filter(|line| line.contains("web_search"))
            .count()
    };
    let send = async |session: String| {
        world
            .send(Sent {
                raw: Some(Bytes::from(with_tools(&tools(), None))),
                path: Some("/providers/spark/v1/messages"),
                session: Some(&session),
                ..Sent::default()
            })
            .await;
    };
    for session in 0..held {
        send(format!("s{session}")).await;
    }
    send("s0".to_owned()).await;
    assert_eq!(dropped(&world), held);
    // One session more puts the oldest out, which is then logged again.
    send("one-more".to_owned()).await;
    send("s0".to_owned()).await;
    assert_eq!(dropped(&world), held + 2);
}
