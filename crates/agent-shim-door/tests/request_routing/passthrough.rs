//! What reaches a provider's server through the pass-through route, and what its client is told when the server refuses, drops or never answers.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_door::passthrough::{PassthroughTarget, create_passthrough_route};
use agent_shim_door::route::{RoutedRequest, SessionIdentity};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{PooledHttpClient, full_body};
use http::{HeaderMap, HeaderValue, Method};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::kept::Kept;
use crate::world::{Sent, Upstream, World, json_answer, lines_saying};

/// A request to `path` through a pass-through to `base_url`, with what the route reported it could not connect to.
async fn through(base_url: &str, path: &str, connect_timeout_ms: u64) -> (Arc<Kept>, Vec<String>) {
    let (_connected, abort) = watch::channel(false);
    through_until(base_url, path, connect_timeout_ms, abort).await
}

async fn through_until(
    base_url: &str,
    path: &str,
    connect_timeout_ms: u64,
    abort: watch::Receiver<bool>,
) -> (Arc<Kept>, Vec<String>) {
    let lookup = DoorLookup::with_custom_resolver(|_| async { Ok(vec![Ipv4Addr::LOCALHOST]) });
    let dialer = DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(lookup),
    );
    let reported = Arc::new(Mutex::new(Vec::new()));
    let route = create_passthrough_route(
        "http:z",
        PassthroughTarget {
            base_url: base_url.to_owned(),
            strip_prefix: Some("/providers/z".to_owned()),
            headroom_upstream: None,
            subject: "provider z".to_owned(),
            connect_timeout_ms,
            could_not_connect: {
                let reported = Arc::clone(&reported);
                Arc::new(move |line| reported.lock().unwrap().push(line.to_owned()))
            },
        },
        Arc::new(PooledHttpClient::new(Arc::new(dialer))),
    );
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("host", "127.0.0.1:1"),
        ("anthropic-beta", "a,b"),
        ("x-unknown", "kept"),
        ("connection", "x-hop"),
        ("x-hop", "dropped"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    let kept = Arc::new(Kept::default());
    let request = RoutedRequest {
        method: Method::POST,
        url: path.to_owned(),
        headers,
        body: full_body(r#"{"model":"m","unknown":1}"#),
        abort,
        session: SessionIdentity::default(),
        door_scoped: false,
    };
    route.serve(request, kept.clone()).await;
    let reported = reported.lock().unwrap().clone();
    (kept, reported)
}

/// A server that takes a connection, says `says` and closes it.
async fn saying(says: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0_u8; 4096]).await;
            let _ = stream.write_all(says.as_bytes()).await;
        }
    });
    port
}

async fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn a_request_reaches_the_server_under_its_base_path_as_it_was_sent() {
    let upstream = Upstream::start().await;
    let base = format!("http://127.0.0.1:{}/api/anthropic/", upstream.port);
    let (kept, _) = through(&base, "/providers/z/v1/messages?beta=true", 5_000).await;
    assert_eq!(kept.status(), Some(200));
    let seen = upstream.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.path, "/api/anthropic/v1/messages?beta=true");
    assert_eq!(seen.body, r#"{"model":"m","unknown":1}"#);
    assert_eq!(
        seen.headers["host"],
        format!("127.0.0.1:{}", upstream.port).as_str()
    );
    assert_eq!(seen.headers["anthropic-beta"], "a,b");
    assert_eq!(seen.headers["x-unknown"], "kept");
    assert!(!seen.headers.contains_key("x-hop"));
}

#[tokio::test]
async fn a_refused_connection_is_a_502_that_names_the_provider_and_why_but_no_credential() {
    let port = closed_port().await;
    let base = format!("http://user:pass@127.0.0.1:{port}/v?key=secret");
    let (kept, reported) = through(&base, "/providers/z/v1/messages", 5_000).await;
    assert_eq!(kept.status(), Some(502));
    let message = kept.message();
    assert!(
        message.contains("provider z") && message.contains(&format!("http://127.0.0.1:{port}/v")),
        "{message}"
    );
    assert!(message.contains("ECONNREFUSED"), "{message}");
    assert_eq!(reported, [message]);
    for hidden in ["user", "pass", "key=", "secret"] {
        assert!(!reported[0].contains(hidden), "{hidden}: {reported:?}");
    }
}

#[tokio::test]
async fn a_server_that_drops_the_request_is_told_apart_from_one_never_reached() {
    for (says, message) in [
        ("", "dropped the connection before answering"),
        (
            "HTTP/1.1 429 Too Many Requests\r\ncontent-length: 90\r\n\r\npart",
            "dropped the connection",
        ),
    ] {
        let base = format!(
            "http://user:pass@127.0.0.1:{}/?key=secret",
            saying(says).await
        );
        let (kept, reported) = through(&base, "/providers/z/v1/messages", 5_000).await;
        assert_eq!(kept.status(), Some(502), "{says:?}");
        assert!(kept.message().contains(message), "{}", kept.text());
        assert!(!kept.text().contains("pass") && !kept.text().contains("secret"));
        assert_eq!(reported, Vec::<String>::new());
    }
}

#[tokio::test]
async fn an_answer_broken_off_after_its_head_is_cut_short() {
    let port = saying("HTTP/1.1 200 OK\r\ncontent-length: 90\r\n\r\npart").await;
    let (kept, _) = through(&format!("http://127.0.0.1:{port}"), "/v1/messages", 5_000).await;
    assert_eq!((kept.status(), kept.text().as_str()), (Some(200), "part"));
    assert_eq!(kept.ended(), Some("destroyed"));
}

#[tokio::test]
async fn only_the_connection_is_bounded_and_not_the_answer() {
    let upstream = Upstream::start().await;
    upstream.answers(|_| {
        std::thread::sleep(Duration::from_millis(250));
        json_answer(200, &json!({ "ok": true }))
    });
    let (kept, _) = through(
        &format!("http://127.0.0.1:{}", upstream.port),
        "/v1/messages",
        100,
    )
    .await;
    assert_eq!(kept.status(), Some(200));
    // An address set aside for documentation, which nothing answers for.
    let (kept, reported) = through("http://192.0.2.1:81", "/v1/messages", 50).await;
    assert_eq!(kept.status(), Some(502));
    assert_eq!(reported.len(), 1);
}

#[tokio::test]
async fn a_client_that_leaves_first_ends_the_request_at_the_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (connected, abort) = watch::channel(false);
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0_u8; 4096]).await.unwrap();
        connected.send_replace(true);
        // The door closes the connection rather than leaving the server to work for nobody.
        tokio::time::timeout(Duration::from_secs(10), async {
            while stream
                .read(&mut [0_u8; 4096])
                .await
                .is_ok_and(|count| count > 0)
            {}
        })
        .await
        .expect("the connection is closed");
    };
    let ((kept, _), ()) = tokio::join!(through_until(&base, "/v1/messages", 5_000, abort), server);
    assert_eq!(kept.status(), Some(502));
}

#[tokio::test]
async fn a_long_refusal_streams_whole_and_a_spent_quota_gains_the_apis_limit_headers() {
    let upstream = Upstream::start().await;
    let long = "x".repeat(40_000);
    upstream.answers({
        let long = long.clone();
        move |_| json_answer(429, &json!({ "error": long }))
    });
    let base = format!("http://127.0.0.1:{}", upstream.port);
    let (kept, _) = through(&base, "/v1/messages", 5_000).await;
    assert_eq!(kept.status(), Some(429));
    assert_eq!(kept.text(), json!({ "error": long }).to_string());
    assert_eq!(kept.header("anthropic-ratelimit-unified-status"), None);
}

#[tokio::test]
async fn a_provider_that_stays_down_is_logged_once_while_it_does() {
    let world = World::start().await;
    let port = closed_port().await;
    world.set_provider(
        "down",
        &json!({ "displayName": "Down", "baseUrl": format!("http://127.0.0.1:{port}"), "credential": { "sources": [{ "literal": "t" }] } }),
    );
    for _ in 0..3 {
        let answered = world
            .send(Sent {
                model: "down/m",
                ..Sent::default()
            })
            .await;
        assert_eq!(answered.status, 502);
    }
    let logged = world.logged();
    assert_eq!(
        logged
            .iter()
            .filter(|line| line.contains("could not"))
            .count(),
        1,
        "{logged:?}"
    );
    assert_eq!(lines_saying(&logged, "provider down").len(), 1);
}
