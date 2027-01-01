//! The request for a provider's model list against a real server: how large a body it reads, that no redirect is followed, and that no error shows a credential.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agent_shim_core::credentials::CredentialTarget;
use agent_shim_core::launcher_core::catalogue::CATALOGUE_BODY_LIMIT_BYTES;
use agent_shim_door::codex::PooledUpstreamFetch;
use agent_shim_door::keepers::{
    CatalogueFetch, CatalogueFetchResponse, UpstreamCatalogueFetch, fetch_catalogue,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::{DnsConfig, DoorLookup};
use agent_shim_net::http_client::PooledHttpClient;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TIMEOUT_MS: u64 = 5_000;

fn live() -> UpstreamCatalogueFetch {
    let dialer = DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(DoorLookup::with_config(DnsConfig::default())),
    );
    let client = PooledHttpClient::new(Arc::new(dialer));
    UpstreamCatalogueFetch(Arc::new(PooledUpstreamFetch::new(Arc::new(client))))
}

/// A server that answers every request with `head` and `body`, and the requests it was sent.
async fn answering(head: &str, body: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::clone(&seen);
    let mut answer = format!(
        "HTTP/1.1 {head}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(&body);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            asked
                .lock()
                .expect("requests")
                .push(String::from_utf8_lossy(&request).into_owned());
            // A client that refuses the body closes the connection before all of it is written.
            let _ = stream.write_all(&answer).await;
        }
    });
    (base, seen)
}

async fn get(base: &str) -> Result<CatalogueFetchResponse, String> {
    let headers = BTreeMap::from([("x-api-key".to_owned(), "a-token".to_owned())]);
    let url = format!("{base}/v1/models");
    live().get_json(&url, headers, TIMEOUT_MS).await
}

/// A list padded to exactly `bytes`.
fn padded(bytes: usize) -> Vec<u8> {
    let (prefix, suffix) = (r#"{"data":[{"id":"m"}],"pad":""#, "\"}");
    let pad = "a".repeat(bytes - prefix.len() - suffix.len());
    format!("{prefix}{pad}{suffix}").into_bytes()
}

#[tokio::test]
async fn a_list_is_read_up_to_the_limit_and_refused_a_byte_past_it() {
    let (base, seen) = answering("200 OK\r\n", padded(CATALOGUE_BODY_LIMIT_BYTES)).await;
    let answer = get(&base).await.expect("a list");
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body["data"], json!([{ "id": "m" }]));
    assert!(
        seen.lock().expect("requests")[0]
            .to_lowercase()
            .contains("x-api-key: a-token")
    );
    let (base, _) = answering("200 OK\r\n", padded(CATALOGUE_BODY_LIMIT_BYTES + 1)).await;
    let refusal = get(&base).await.expect_err("too large");
    assert!(refusal.contains("limit"), "{refusal}");
}

#[tokio::test]
async fn a_list_that_opens_with_a_byte_order_mark_is_read_without_it() {
    let list = b"\xEF\xBB\xBF{\"data\":[{\"id\":\"m\"}]}".to_vec();
    let (base, _) = answering("200 OK\r\n", list).await;
    let answer = get(&base).await.expect("a list");
    assert_eq!(answer.body, json!({ "data": [{ "id": "m" }] }));
}

#[tokio::test]
async fn a_redirect_is_named_and_never_followed() {
    let (other, other_seen) = answering("200 OK\r\n", b"{}".to_vec()).await;
    let list = br#"{"data":[{"id":"m"}]}"#.to_vec();
    for (head, body, located) in [
        (
            format!("302 Found\r\nlocation: {other}/v1/models\r\n"),
            Vec::new(),
            true,
        ),
        ("302 Found\r\n".to_owned(), Vec::new(), false),
        (
            format!("200 OK\r\nlocation: {other}/v1/models\r\n"),
            list.clone(),
            true,
        ),
        ("200 OK\r\n".to_owned(), list, false),
    ] {
        let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let (base, _) = answering(&head, body).await;
        let answer = get(&base).await.expect("an answer");
        assert_eq!(answer.status.to_string(), head[..3]);
        assert_eq!(answer.located, Some(located), "{head}");
        assert_eq!(answer.body, parsed);
    }
    assert!(other_seen.lock().expect("requests").is_empty());
}

#[tokio::test]
async fn a_failure_names_the_url_without_its_userinfo_or_query() {
    for base in [
        "https://user:pass-marker@127.0.0.1:1/api?key=key-marker",
        "http://user:pass-marker@127.0.0.1:1/api?key=key-marker",
    ] {
        let failure = fetch_catalogue(
            base,
            None,
            CredentialTarget::Bearer,
            "token-marker",
            &live(),
            &|| 0.0,
        )
        .await
        .expect_err("nothing listens there")
        .message;
        assert!(
            failure.contains("://127.0.0.1:1/api/v1/models"),
            "{failure}"
        );
        assert!(!failure.contains("marker"), "{failure}");
    }
}
