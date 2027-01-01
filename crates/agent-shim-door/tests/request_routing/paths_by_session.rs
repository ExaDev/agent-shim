//! Every kind of request path the door sees, from every kind of session: a request that goes to a provider reaches it as it was sent, in method, path, headers, bytes and framing, and one that is no Messages request moves no session's context.

use agent_shim_core::stores::route_overrides::RouteOverridesRead;
use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};

use crate::world::{Sent, World, json_answer};

/// The name every world's override sends to provider `z`, which no request under test carries.
const OVERRIDDEN: &str = "claude-opus-5-5";
const MESSAGE: &str =
    r#"{"model":"claude-sonnet-5-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
const BATCH: &str = r#"{"requests":[{"custom_id":"a","params":{"model":"claude-sonnet-5-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}}]}"#;

/// What a path is to the door.
#[derive(Clone, Copy, PartialEq)]
enum Path {
    /// A Messages request, whose model the door reads and may map.
    Inference,
    /// Another path under `/v1/messages`, which goes where the session's context says.
    Messages,
    /// A path only a session launched on a provider sends there.
    Api,
    /// A Remote Control path, which no provider serves.
    SelfHost,
}

use Path::{Api, Inference, Messages, SelfHost};

const PATHS: [(&str, &str, &str, Path); 18] = [
    ("POST", "/v1/messages", MESSAGE, Inference),
    ("POST", "/v1/messages?beta=true", MESSAGE, Inference),
    ("POST", "/v1/messages/count_tokens", MESSAGE, Inference),
    ("POST", "/v1/messages/batches", BATCH, Messages),
    ("POST", "/v1/messages/", BATCH, Messages),
    ("POST", "/v1/messages/batches/abc/cancel", "{}", Messages),
    ("GET", "/v1/messages/batches?limit=2", "", Messages),
    ("GET", "/v1/messages/batches/abc", "", Messages),
    ("GET", "/v1/messages/batches/abc/results", "", Messages),
    ("GET", "/v1/messages", "", Messages),
    ("GET", "/v1/models", "", Api),
    ("GET", "/v1/organizations/o/usage", "", Api),
    ("POST", "/v1/files", "{}", Api),
    ("GET", "/v1/code/sessions/abc", "", SelfHost),
    ("POST", "/v1/sessions", "{}", SelfHost),
    ("POST", "/providers/z/v1/messages", MESSAGE, Inference),
    ("POST", "/providers/z/v1/messages/batches", BATCH, Messages),
    (
        "GET",
        "/providers/z/v1/messages/batches/abc/results",
        "",
        Messages,
    ),
];

/// A kind of session: the name its main loop asked for first, the class of the request under test, the provider it was launched on, and whether its context is a provider's.
type Kind = (
    Option<&'static str>,
    &'static str,
    Option<&'static str>,
    bool,
);

const KINDS: [Kind; 12] = [
    (None, "main", None, false),
    (None, "auxiliary", None, false),
    (Some("z/glm-5.3"), "main", None, true),
    (Some("bare"), "main", None, true),
    (Some("z/glm-5.3"), "auxiliary", None, true),
    (Some("auto/z/sonnet"), "main", None, true),
    (Some("auto/provider:z"), "auxiliary", None, true),
    (Some(OVERRIDDEN), "main", None, true),
    (Some(OVERRIDDEN), "auxiliary", None, true),
    (Some("anthropic/claude-sonnet-5-5"), "main", None, false),
    (
        Some("anthropic/claude-sonnet-5-5"),
        "auxiliary",
        None,
        false,
    ),
    (None, "main", Some("z"), true),
];

async fn world() -> World {
    let world = World::with(Box::new(|deps, _| {
        let table = json!({ "schemaVersion": 1, "global": { OVERRIDDEN: "z/glm-5.3" } });
        deps.route_overrides = Some(std::sync::Arc::new(move || {
            Ok(RouteOverridesRead::Table(table.clone()))
        }));
    }))
    .await;
    for (name, model) in [("z", "z-main"), ("bare", "bare-main")] {
        world.set_provider(
            name,
            &json!({ "displayName": name, "baseUrl": world.base_url(), "credential": { "sources": [{ "literal": "t" }] }, "env": { "ANTHROPIC_DEFAULT_SONNET_MODEL": model } }),
        );
    }
    // Statuses of the server's own, so one the door made up shows.
    world.upstream.answers(|seen| {
        let status = if seen.method == Method::POST { 201 } else { 202 };
        json_answer(
            status,
            &json!({ "type": "message", "model": "served", "usage": { "input_tokens": 1, "output_tokens": 1 } }),
        )
    });
    world
}

async fn check(kind: Kind, path: (&'static str, &'static str, &'static str, Path), chunked: bool) {
    let (establish, class, provider, on_provider) = kind;
    let (method, url, body, sort) = path;
    let case = format!(
        "{method} {url} (chunked: {chunked}) after {establish:?} as {class} launched on {provider:?}"
    );
    let world = world().await;
    if let Some(model) = establish {
        world
            .send(Sent {
                model,
                class: Some("main"),
                ..Sent::default()
            })
            .await;
    }
    let scoped = url.strip_prefix("/providers/z");
    // A main loop's Claude name that no override covers takes back a context only an override chose.
    let lapses = establish == Some(OVERRIDDEN) && class == "main" && sort == Inference;
    let to_provider = scoped.is_some()
        || match sort {
            Inference => on_provider && !lapses,
            Messages => on_provider,
            Api => provider.is_some(),
            SelfHost => false,
        };
    let before = world.context();
    let received = world.upstream.seen.lock().unwrap().len();
    let to_anthropic = world.anthropic_models().len();
    let answered = world
        .send(Sent {
            raw: Some(Bytes::from_static(body.as_bytes())),
            class: Some(class),
            provider,
            path: Some(url),
            headers: &[("x-probe", "kept")],
            method: Some(method.parse().expect("a method")),
            chunked,
            ..Sent::default()
        })
        .await;
    let seen = world.upstream.seen.lock().unwrap()[received..].to_vec();
    if to_provider {
        let [seen] = seen.as_slice() else {
            panic!("{case}: {seen:?} {}", answered.text)
        };
        assert_eq!(seen.method, method, "{case}");
        assert_eq!(seen.path, scoped.unwrap_or(url), "{case}");
        assert_eq!(seen.headers["x-probe"], "kept", "{case}");
        let status = if method == "POST" { 201 } else { 202 };
        assert_eq!(answered.status, status, "{case}: {}", answered.text);
        if sort != Inference {
            assert_eq!(seen.body, body, "{case}");
            let framed = |name: &str| seen.headers.get(name).and_then(|value| value.to_str().ok());
            if chunked {
                assert_eq!(framed("transfer-encoding"), Some("chunked"), "{case}");
            } else if !body.is_empty() {
                let length = body.len().to_string();
                assert_eq!(framed("content-length"), Some(length.as_str()), "{case}");
            }
        } else {
            let sent: Value = serde_json::from_str(&seen.body).expect("a JSON body");
            assert_eq!(sent["max_tokens"], 16, "{case}");
        }
    } else {
        assert!(seen.is_empty(), "{case}: {seen:?}");
        assert_eq!(
            world.anthropic_models().len(),
            to_anthropic + 1,
            "{case}: {}",
            answered.text
        );
    }
    if sort != Inference {
        assert_eq!(world.context(), before, "{case}");
    }
}

#[tokio::test]
async fn a_request_goes_where_its_session_and_path_say_as_it_was_sent() {
    for kind in KINDS {
        for path in PATHS {
            check(kind, path, false).await;
            if !path.2.is_empty() {
                check(kind, path, true).await;
            }
        }
    }
}
