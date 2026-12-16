//! Self-hosted Remote Control web client page behind the per-generation control token.
//!
//! Mirrors `src/frontdoor/rcClientPage.ts`.

use agent_shim_net::http_client::{BoxBody, full_body};
use http::header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use serde_json::json;

use crate::capability::is_live_capability;
use crate::listeners::{PrePipelineHandler, PrePipelineSurface};

/// URL path prefix serving the self-hosted Remote Control web client.
pub const RC_CLIENT_PATH: &str = "/__agent-shim/client";

/// Self-contained HTML/CSS/JS document served at [`RC_CLIENT_PATH`].
pub const RC_CLIENT_PAGE_HTML: &str = include_str!("../assets/rc-client.html");

const RC_CLIENT_CSP: &str =
    "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'";

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' => {
                out.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2])) {
                    out.push((hi << 4) | lo);
                    idx += 3;
                } else {
                    out.push(b'%');
                    idx += 1;
                }
            }
            b => {
                out.push(b);
                idx += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn page_token_of(req: &Request<BoxBody>) -> Option<String> {
    if let Some(auth) = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let prefix = "bearer ";
        if auth.len() >= prefix.len() && auth[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return Some(auth[prefix.len()..].to_owned());
        }
    }
    let query = req.uri().query()?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && percent_decode(k) == "token"
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn plain_response(status: StatusCode, body: &'static str) -> Response<BoxBody> {
    let mut resp = Response::new(full_body(body));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    resp
}

fn serve_rc_client_page(expected_token: &str, req: &Request<BoxBody>) -> Option<Response<BoxBody>> {
    let pathname = req.uri().path();
    if pathname != RC_CLIENT_PATH && !pathname.starts_with(&format!("{RC_CLIENT_PATH}/")) {
        return None;
    }
    if pathname != RC_CLIENT_PATH && pathname != format!("{RC_CLIENT_PATH}/") {
        return Some(plain_response(
            StatusCode::NOT_FOUND,
            "no such page under the door's client prefix",
        ));
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let mut resp = plain_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "the door's web client page is read-only",
        );
        resp.headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return Some(resp);
    }
    let presented = page_token_of(req);
    let authorized = presented
        .as_deref()
        .is_some_and(|token| is_live_capability(token, &[expected_token]));
    if !authorized {
        let body = json!({
            "error": "the door's web client demands this generation's control token, as a Bearer credential or the token query parameter"
        })
        .to_string();
        let mut resp = Response::new(full_body(body));
        *resp.status_mut() = StatusCode::UNAUTHORIZED;
        resp.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return Some(resp);
    }

    let body = if req.method() == Method::HEAD {
        full_body("")
    } else {
        full_body(RC_CLIENT_PAGE_HTML)
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    resp.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        "content-security-policy",
        HeaderValue::from_static(RC_CLIENT_CSP),
    );
    Some(resp)
}

/// Builds the pre-pipeline surface serving [`RC_CLIENT_PAGE_HTML`] behind `expected_token`.
#[must_use]
pub fn create_rc_client_page(expected_token: String) -> PrePipelineSurface {
    let handle: PrePipelineHandler = std::sync::Arc::new(move |req, _peer, _cancel| {
        let token = expected_token.clone();
        Box::pin(async move { serve_rc_client_page(&token, &req) })
    });
    PrePipelineSurface {
        path_prefix: RC_CLIENT_PATH.to_owned(),
        handle,
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use http_body_util::BodyExt;
    use tokio::sync::watch;

    use super::*;

    const TEST_TOKEN: &str = "unit-control-token-secret-123";

    async fn dispatch(
        surface: &PrePipelineSurface,
        method: Method,
        uri: &str,
        bearer: Option<&str>,
    ) -> Option<(StatusCode, http::HeaderMap, String)> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = bearer {
            builder = builder.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        let req = builder.body(full_body("")).expect("build req");
        let peer: SocketAddr = "127.0.0.1:12345".parse().expect("addr");
        let (_tx, rx) = watch::channel(false);
        let resp = (surface.handle)(req, peer, rx).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("utf8");
        Some((status, headers, text))
    }

    #[tokio::test]
    async fn gate_serves_page_with_strict_csp_and_rejects_unauthorized_or_wrong_method() {
        let surface = create_rc_client_page(TEST_TOKEN.to_owned());

        let (st, hdrs, body) = dispatch(&surface, Method::GET, RC_CLIENT_PATH, None)
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(
            hdrs.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(body.contains("control token"));

        let (st, _, _) = dispatch(&surface, Method::GET, RC_CLIENT_PATH, Some("wrong"))
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let (st, hdrs, body) = dispatch(&surface, Method::GET, RC_CLIENT_PATH, Some(TEST_TOKEN))
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            hdrs.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            hdrs.get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            hdrs.get("referrer-policy").and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert_eq!(
            hdrs.get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            hdrs.get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some(RC_CLIENT_CSP)
        );
        assert_eq!(body, RC_CLIENT_PAGE_HTML);
        assert!(!body.contains(TEST_TOKEN));

        let query_uri = format!("{RC_CLIENT_PATH}?token=unit-control-token-secret-123");
        let (st, _, body_q) = dispatch(&surface, Method::GET, &query_uri, None)
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body_q, RC_CLIENT_PAGE_HTML);
        assert!(!body_q.contains(TEST_TOKEN));

        let slash_uri = format!("{RC_CLIENT_PATH}/");
        let (st, _, _) = dispatch(&surface, Method::GET, &slash_uri, Some(TEST_TOKEN))
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::OK);

        let (st, _, head_body) = dispatch(&surface, Method::HEAD, RC_CLIENT_PATH, Some(TEST_TOKEN))
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::OK);
        assert!(head_body.is_empty());

        let (st, hdrs, _) = dispatch(&surface, Method::POST, RC_CLIENT_PATH, Some(TEST_TOKEN))
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            hdrs.get(ALLOW).and_then(|v| v.to_str().ok()),
            Some("GET, HEAD")
        );

        let deeper = format!("{RC_CLIENT_PATH}/elsewhere");
        let (st, _, _) = dispatch(&surface, Method::GET, &deeper, Some(TEST_TOKEN))
            .await
            .expect("matched");
        assert_eq!(st, StatusCode::NOT_FOUND);

        assert!(
            dispatch(
                &surface,
                Method::GET,
                "/__agent-shim/other",
                Some(TEST_TOKEN)
            )
            .await
            .is_none()
        );
    }
}
