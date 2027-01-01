//! What a scan of a request body reports and hands on, whatever chunks the body arrives in.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

use agent_shim_core::credentials::lending::WEB_SEARCH_BODY_CAP_BYTES;
use agent_shim_door::request_scan::{
    LendWebSearchFn, REQUEST_SCAN_CAP_BYTES, RequestScan, scan_request_head, with_lent_web_search,
};
use agent_shim_door::route::{RoutedRequest, SessionIdentity};
use agent_shim_net::http_client::{BoxBody, channel_body};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, header};
use http_body_util::BodyExt;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

/// How far past a boundary the padding of a body runs.
const TAIL_BYTES: usize = 100;

fn request_over(headers: HeaderMap, body: BoxBody) -> RoutedRequest {
    let (_abort, aborted) = watch::channel(false);
    RoutedRequest {
        method: Method::POST,
        url: "/v1/messages".to_owned(),
        headers,
        body,
        abort: aborted,
        session: SessionIdentity::default(),
        door_scoped: false,
    }
}

/// A body that arrives as `chunks` and then ends, with the failure `error` names when it has one.
fn arriving(chunks: Vec<Bytes>, error: Option<&'static str>) -> BoxBody {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        for chunk in chunks {
            if tx.send(Ok(chunk)).await.is_err() {
                return;
            }
        }
        if let Some(error) = error {
            let _ = tx.send(Err(std::io::Error::other(error))).await;
        }
    });
    channel_body(rx)
}

fn framed(body: &str, chunk_bytes: usize) -> Vec<Bytes> {
    body.as_bytes()
        .chunks(chunk_bytes)
        .map(Bytes::copy_from_slice)
        .collect()
}

async fn head_of(chunks: Vec<Bytes>, inspect: Option<usize>) -> RequestScan {
    scan_request_head(
        request_over(HeaderMap::new(), arriving(chunks, None)),
        false,
        inspect,
        None,
    )
    .await
}

async fn head_of_text(text: &str) -> RequestScan {
    head_of(framed(text, text.len()), None).await
}

async fn read_out(scan: RequestScan) -> String {
    let bytes = scan.replayed.body.collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn the_model_found_does_not_depend_on_how_the_body_is_framed() {
    for (position, expected) in [(100, Some("auto")), (65_000, Some("auto")), (70_000, None)] {
        let body = format!(
            r#"{{"pad":"{}","model":"auto","max_tokens":1024}}"#,
            "x".repeat(position)
        );
        for chunk in [body.len(), 4096, 1000, 100] {
            let scan = head_of(framed(&body, chunk), None).await;
            assert_eq!(
                scan.model.as_deref(),
                expected,
                "{position} bytes in, chunks of {chunk}"
            );
        }
    }
}

#[tokio::test]
async fn a_second_model_field_is_seen_or_not_whatever_the_chunks() {
    for (gap, expected) in [
        (100, true),
        (REQUEST_SCAN_CAP_BYTES - 64, true),
        (REQUEST_SCAN_CAP_BYTES + 64, false),
    ] {
        let body = format!(r#"{{"model":"a","pad":"{}","model":"b"}}"#, "x".repeat(gap));
        for chunk in [body.len(), REQUEST_SCAN_CAP_BYTES, 4096, 1000, 7] {
            let scan = head_of(framed(&body, chunk), Some(REQUEST_SCAN_CAP_BYTES)).await;
            assert_eq!(
                scan.has_several_model_fields(),
                expected,
                "a gap of {gap}, chunks of {chunk}"
            );
        }
    }
    let unasked = head_of_text(r#"{"model":"a","model":"b"}"#).await;
    assert!(!unasked.has_several_model_fields());
}

#[tokio::test]
async fn the_cap_on_the_text_looked_in_is_exact() {
    let model_closing_at = |closes_at: usize| {
        let (lead, field) = (r#"{"pad":""#, r#"","model":"auto""#);
        let pad = "x".repeat(closes_at - lead.len() - field.len());
        format!(
            "{lead}{pad}{field}{}",
            "y".repeat(REQUEST_SCAN_CAP_BYTES + TAIL_BYTES)
        )
    };
    let at_cap = head_of_text(&model_closing_at(REQUEST_SCAN_CAP_BYTES)).await;
    assert_eq!(at_cap.model.as_deref(), Some("auto"));
    let past_cap = head_of_text(&model_closing_at(REQUEST_SCAN_CAP_BYTES + 1)).await;
    assert_eq!(past_cap.model, None);

    for (colon_at, expected) in [
        (REQUEST_SCAN_CAP_BYTES, true),
        (REQUEST_SCAN_CAP_BYTES + 1, false),
    ] {
        let (lead, key) = (r#"{"model":"a","pad":""#, r#"","model":"#);
        let pad = "x".repeat(colon_at - lead.len() - key.len());
        let body = format!(r#"{lead}{pad}{key}"b","z":"{}"}}"#, "y".repeat(TAIL_BYTES));
        let scan = head_of(framed(&body, body.len()), Some(REQUEST_SCAN_CAP_BYTES)).await;
        assert_eq!(
            scan.has_several_model_fields(),
            expected,
            "a colon at byte {colon_at}"
        );
    }
}

#[tokio::test]
async fn max_tokens_is_read_only_when_its_number_is_complete_and_an_integer() {
    for (text, expected) in [
        (
            r#"{"model":"m","max_tokens":1024,"messages":[]}"#,
            Some(1024),
        ),
        (r#"{"model":"m","max_tokens":1024}"#, Some(1024)),
        (r#"{"model":"m","max_tokens":1024 }"#, Some(1024)),
        (r#"{"model":"m","max_tokens":16.5,"messages":[]}"#, None),
        (r#"{"model":"m","max_tokens":1.0e3,"messages":[]}"#, None),
        (r#"{"model":"m","max_tokens":1e3,"messages":[]}"#, None),
        (r#"{"model":"m","x":{"max_tokens":1024}}"#, Some(1024)),
        (
            r#"{"model":"m","max_tokens":16.5,"x":{"max_tokens":1024}}"#,
            None,
        ),
    ] {
        assert_eq!(head_of_text(text).await.max_tokens, expected, "{text}");
    }
    let cut = vec![
        Bytes::from_static(br#"{"model":"m","max_tokens":1"#),
        Bytes::from_static(br#"024,"messages":[]}"#),
    ];
    assert_eq!(head_of(cut, None).await.max_tokens, None);
    let pad = "x".repeat(REQUEST_SCAN_CAP_BYTES - 40);
    let cut_by_cap = vec![
        Bytes::from(format!(r#"{{"model":"m","pad":"{pad}","max_tokens":1"#)),
        Bytes::from_static(b"024}"),
    ];
    assert_eq!(head_of(cut_by_cap, None).await.max_tokens, None);
}

#[tokio::test]
async fn tools_are_a_textual_match_and_an_escaped_model_name_is_read_whole() {
    assert!(
        head_of_text(r#"{"model":"m","messages":[{"content":{"tools":[{"a":1}]}}]}"#)
            .await
            .tools_present
    );
    assert!(
        !head_of_text(r#"{"model":"m","messages":[{"content":"\"tools\":[{ in text"}]}"#)
            .await
            .tools_present
    );
    assert_eq!(
        head_of_text(r#"{"model":"a\"b"}"#).await.model.as_deref(),
        Some("a\"b")
    );
}

#[tokio::test]
async fn every_byte_is_replayed_once_and_in_order_whichever_scan_read_it() {
    let body = format!(r#"{{"model":"m","text":"{}"}}"#, "é€".repeat(40_000));
    for whole in [false, true] {
        for chunk in [1, 4096] {
            let incoming = request_over(HeaderMap::new(), arriving(framed(&body, chunk), None));
            let scan = scan_request_head(incoming, whole, None, None).await;
            assert_eq!(scan.model.as_deref(), Some("m"));
            if whole {
                assert_eq!(scan.bytes.as_deref(), Some(body.as_bytes()));
            }
            assert!(
                read_out(scan).await == body,
                "whole {whole}, chunks of {chunk}"
            );
        }
    }
}

#[tokio::test]
async fn a_body_the_client_aborts_settles_the_scan_and_fails_the_replay() {
    let cut = vec![Bytes::from_static(br#"{"max_tokens":16"#)];
    let scan = scan_request_head(
        request_over(HeaderMap::new(), arriving(cut, Some("aborted"))),
        false,
        None,
        None,
    )
    .await;
    assert_eq!((scan.model.as_deref(), scan.max_tokens), (None, None));
    let mut replay = scan.replayed.body;
    let first = replay.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], br#"{"max_tokens":16"#);
    assert!(
        replay
            .frame()
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("aborted")
    );
    assert!(replay.frame().await.is_none());

    let decided = vec![Bytes::from_static(br#"{"model":"m","#)];
    let scan = scan_request_head(
        request_over(HeaderMap::new(), arriving(decided, Some("aborted"))),
        false,
        None,
        None,
    )
    .await;
    assert_eq!(scan.model.as_deref(), Some("m"));
    assert!(scan.replayed.body.collect().await.is_err());
}

#[tokio::test]
async fn a_whole_body_is_held_to_its_limit_and_the_rest_of_it_still_drains() {
    const LIMIT: usize = 64;
    let body_of = |length: usize| format!(r#"{{"model":"m"{}}}"#, " ".repeat(length - 13));
    for declared in [false, true] {
        for (length, too_large) in [(LIMIT, false), (LIMIT + 1, true)] {
            let body = body_of(length);
            let mut headers = HeaderMap::new();
            if declared {
                headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
            }
            let incoming = request_over(headers, arriving(framed(&body, LIMIT / 2 + 1), None));
            let scan = scan_request_head(incoming, true, None, Some(LIMIT)).await;
            assert_eq!(
                scan.too_large, too_large,
                "{length} bytes, declared {declared}"
            );
            if declared && too_large {
                assert_eq!(
                    read_out(scan).await,
                    body,
                    "nothing was read before the refusal"
                );
            }
        }
    }
    let chunks = ["a", "b", "c", "d"]
        .map(|letter| Bytes::from(letter.repeat(LIMIT / 2)))
        .to_vec();
    let scan = scan_request_head(
        request_over(HeaderMap::new(), arriving(chunks, None)),
        true,
        None,
        Some(LIMIT),
    )
    .await;
    assert!(scan.too_large);
    assert_eq!(read_out(scan).await, "d".repeat(LIMIT / 2));
}

#[tokio::test]
async fn a_head_scan_that_has_read_the_cap_settles_without_waiting_for_more() {
    let (tx, rx) = mpsc::channel(1);
    tx.send(Ok(Bytes::from("x".repeat(REQUEST_SCAN_CAP_BYTES))))
        .await
        .unwrap();
    let scan = scan_request_head(
        request_over(HeaderMap::new(), channel_body(rx)),
        false,
        None,
        None,
    )
    .await;
    assert_eq!(
        (scan.model.as_deref(), scan.head_bytes),
        (None, REQUEST_SCAN_CAP_BYTES)
    );
    drop(tx);
}

const SEARCH: &str = r#"{"model":"claude-haiku-4-5","tools":[{"type":"web_search_20250305"}]}"#;

/// A Messages POST on the borrower's own login, of `text`, declaring `length`.
fn borrowed(text: &'static str, length: Option<usize>) -> RoutedRequest {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer borrower"),
    );
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    request_over(headers, arriving(framed(text, 16), None))
}

fn lender() -> LendWebSearchFn {
    Arc::new(|identity| {
        let bearer = (identity == "borrower").then(|| "lender".to_owned());
        Box::pin(async move { Ok(bearer) })
    })
}

#[tokio::test]
async fn only_a_declared_web_search_of_an_identity_with_a_lender_leaves_its_own_login() {
    let length = Some(SEARCH.len());
    let conversation = r#"{"model":"claude-haiku-4-5","messages":[]}"#;
    let over = Some(WEB_SEARCH_BODY_CAP_BYTES + 1);
    let elsewhere = |change: fn(&mut RoutedRequest)| {
        let mut request = borrowed(SEARCH, length);
        change(&mut request);
        request
    };
    let lend = lender();
    for (what, request, identity, lent) in [
        ("a search", borrowed(SEARCH, length), Some("borrower"), true),
        (
            "a conversation",
            borrowed(conversation, Some(conversation.len())),
            Some("borrower"),
            false,
        ),
        ("no lender", borrowed(SEARCH, length), Some("other"), false),
        ("no identity", borrowed(SEARCH, length), None, false),
        (
            "more than the cap",
            borrowed(SEARCH, over),
            Some("borrower"),
            false,
        ),
        ("no length", borrowed(SEARCH, None), Some("borrower"), false),
        (
            "a GET",
            elsewhere(|request| request.method = Method::GET),
            Some("borrower"),
            false,
        ),
        (
            "another path",
            elsewhere(|request| request.url = "/v1/models".to_owned()),
            Some("borrower"),
            false,
        ),
        (
            "a provider",
            elsewhere(|request| request.session.provider = Some("spark".to_owned())),
            Some("borrower"),
            false,
        ),
    ] {
        let sent = with_lent_web_search(request, identity, Some(&lend))
            .await
            .expect(what);
        let bearer = if lent {
            "Bearer lender"
        } else {
            "Bearer borrower"
        };
        assert_eq!(sent.headers[header::AUTHORIZATION], bearer, "{what}");
        let body = sent.body.collect().await.unwrap().to_bytes();
        assert_eq!(
            body,
            if what == "a conversation" {
                conversation
            } else {
                SEARCH
            },
            "{what}"
        );
    }
    let unlent = with_lent_web_search(borrowed(SEARCH, length), Some("borrower"), None)
        .await
        .unwrap();
    assert_eq!(unlent.headers[header::AUTHORIZATION], "Bearer borrower");
}

#[tokio::test]
async fn a_body_past_the_length_it_declared_is_refused_rather_than_sent_without_its_start() {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        for _ in 0..2 {
            let _ = tx
                .send(Ok(Bytes::from("x".repeat(WEB_SEARCH_BODY_CAP_BYTES))))
                .await;
        }
    });
    let mut request = borrowed(SEARCH, Some(SEARCH.len()));
    request.body = channel_body(rx);
    let refused = with_lent_web_search(request, Some("borrower"), Some(&lender())).await;
    assert!(refused.is_err_and(|error| error.contains("then sent more")));
}
