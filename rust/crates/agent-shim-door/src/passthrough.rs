//! Streaming Anthropic-compatible HTTP/HTTPS passthrough route with 429 unified quota-refusal
//! translation and bounded connect timeouts matching `src/frontdoor/passthrough.ts`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::HOST;
use http::{HeaderMap, Request};
use http_body_util::BodyExt;

use agent_shim_core::check_report::{could_not_connect_message, display_base_url};
use agent_shim_core::usage::unified_refusal::quota_refusal_headers;
use agent_shim_host::dial_target_of;
use agent_shim_net::error::NetError;
use agent_shim_net::http_client::{HttpTarget, PooledHttpClient, forwardable_headers};

use crate::route::{FrontDoorRoute, RoutedRequest, RoutedResponse, error_body};

/// Response error body cap held back on HTTP 429 before emitting headers (`16_384` bytes).
pub const REFUSAL_BODY_LIMIT_BYTES: usize = 16_384;

/// Upstream target configuration for [`PassthroughRoute`] (`PassthroughTarget`).
#[derive(Clone)]
pub struct PassthroughTarget {
    pub base_url: String,
    pub strip_prefix: Option<String>,
    pub headroom_upstream: Option<String>,
    pub subject: String,
    pub connect_timeout_ms: u64,
    pub could_not_connect: Arc<dyn Fn(&str) + Send + Sync>,
}

impl std::fmt::Debug for PassthroughTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PassthroughTarget")
            .field("base_url", &self.base_url)
            .field("strip_prefix", &self.strip_prefix)
            .field("headroom_upstream", &self.headroom_upstream)
            .field("subject", &self.subject)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .finish_non_exhaustive()
    }
}

fn base_pathname(base_url: &str) -> String {
    let Some(after_scheme) = base_url.split_once("://").map(|(_, r)| r) else {
        return String::new();
    };
    let Some(slash) = after_scheme.find('/') else {
        return String::new();
    };
    let tail = &after_scheme[slash..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    tail[..path_end].trim_end_matches('/').to_owned()
}

fn response_headers_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let cleaned = forwardable_headers(headers);
    let mut out = BTreeMap::new();
    for (name, val) in &cleaned {
        let key = name.as_str().to_owned();
        let val_str = val.to_str().unwrap_or_default();
        out.entry(key)
            .and_modify(|existing: &mut String| {
                existing.push_str(", ");
                existing.push_str(val_str);
            })
            .or_insert_with(|| val_str.to_owned());
    }
    out
}

fn now_epoch_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1_000.0).floor())
}

/// Streaming HTTP/HTTPS passthrough [`FrontDoorRoute`] backed by [`PooledHttpClient`].
pub struct PassthroughRoute {
    name: String,
    target: PassthroughTarget,
    client: Arc<PooledHttpClient>,
    extra_ca_pems: Vec<String>,
    ca_only: bool,
}

impl std::fmt::Debug for PassthroughRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PassthroughRoute")
            .field("name", &self.name)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl PassthroughRoute {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        target: PassthroughTarget,
        client: Arc<PooledHttpClient>,
    ) -> Self {
        Self {
            name: name.into(),
            target,
            client,
            extra_ca_pems: Vec::new(),
            ca_only: false,
        }
    }

    #[must_use]
    pub fn with_tls_roots(mut self, extra_ca_pems: Vec<String>, ca_only: bool) -> Self {
        self.extra_ca_pems = extra_ca_pems;
        self.ca_only = ca_only;
        self
    }

    fn http_target(&self) -> Result<HttpTarget, String> {
        let (host, port) = dial_target_of(&self.target.base_url)?;
        let tls = self
            .target
            .base_url
            .to_ascii_lowercase()
            .starts_with("https://");
        let mut target = if tls {
            HttpTarget::https(host, port)
        } else {
            HttpTarget::http(host, port)
        };
        target.extra_ca_pems.clone_from(&self.extra_ca_pems);
        target.ca_only = self.ca_only;
        Ok(target)
    }
}

/// Constructs a passthrough route (`createPassthroughRoute`).
#[must_use]
pub fn create_passthrough_route(
    name: impl Into<String>,
    target: PassthroughTarget,
    client: Arc<PooledHttpClient>,
) -> Arc<dyn FrontDoorRoute> {
    Arc::new(PassthroughRoute::new(name, target, client))
}

impl FrontDoorRoute for PassthroughRoute {
    fn name(&self) -> &str {
        &self.name
    }

    fn headroom_eligible(&self) -> bool {
        true
    }

    fn headroom_upstream(&self) -> Option<&str> {
        self.target.headroom_upstream.as_deref()
    }

    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let http_target = match self.http_target() {
                Ok(t) => t,
                Err(err) => {
                    let msg = could_not_connect_message(
                        &self.target.subject,
                        &self.target.base_url,
                        &err,
                    );
                    (self.target.could_not_connect)(&msg);
                    let mut h = BTreeMap::new();
                    h.insert("content-type".to_owned(), "application/json".to_owned());
                    response.start(502, h);
                    response.write(Bytes::from(error_body(502, &msg))).await;
                    response.end().await;
                    return;
                }
            };

            let (raw_path, query) = match request.url.find('?') {
                Some(idx) => {
                    let suffix = &request.url[idx..];
                    (&request.url[..idx], if suffix == "?" { "" } else { suffix })
                }
                None => (request.url.as_str(), ""),
            };
            let stripped_path = match self.target.strip_prefix.as_deref() {
                Some(prefix) if raw_path.starts_with(prefix) => &raw_path[prefix.len()..],
                _ => raw_path,
            };
            let forward_uri = format!(
                "{}{}{}",
                base_pathname(&self.target.base_url),
                stripped_path,
                query
            );
            let mut forward_headers = forwardable_headers(&request.headers);
            forward_headers.remove(HOST);

            let mut req_builder = Request::builder()
                .method(request.method.clone())
                .uri(forward_uri);
            if let Some(h) = req_builder.headers_mut() {
                *h = forward_headers;
            }
            let Ok(outbound) = req_builder.body(request.body) else {
                response.destroy();
                return;
            };

            let mut abort_rx = request.abort;
            let timeout_dur = Duration::from_millis(self.target.connect_timeout_ms.max(1));

            let upstream_fut =
                self.client
                    .send_with_connect_timeout(&http_target, outbound, timeout_dur);
            let upstream_resp = tokio::select! {
                biased;
                res = upstream_fut => match res {
                    Ok(r) => r,
                    Err(err) => {
                        let connected = matches!(err, NetError::Http(_));
                        let msg = if connected {
                            format!(
                                "{} at {} dropped the connection before answering: {err}",
                                self.target.subject,
                                display_base_url(&self.target.base_url)
                            )
                        } else {
                            let m = could_not_connect_message(
                                &self.target.subject,
                                &self.target.base_url,
                                &err.to_string(),
                            );
                            (self.target.could_not_connect)(&m);
                            m
                        };
                        let mut h = BTreeMap::new();
                        h.insert("content-type".to_owned(), "application/json".to_owned());
                        response.start(502, h);
                        response.write(Bytes::from(error_body(502, &msg))).await;
                        response.end().await;
                        return;
                    }
                },
                () = async {
                    loop {
                        if *abort_rx.borrow_and_update() {
                            return;
                        }
                        if abort_rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => {
                    return;
                }
            };

            let status = upstream_resp.status().as_u16();
            let mut head = response_headers_map(upstream_resp.headers());
            let mut body = upstream_resp.into_body();
            let mut held: Vec<Bytes> = Vec::new();
            let mut finished = false;

            if status == 429 {
                let mut held_bytes = 0usize;
                while held_bytes <= REFUSAL_BODY_LIMIT_BYTES {
                    match body.frame().await {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                held_bytes = held_bytes.saturating_add(data.len());
                                held.push(data);
                            }
                        }
                        Some(Err(_)) => {
                            let msg = format!(
                                "{} at {} dropped the connection",
                                self.target.subject,
                                display_base_url(&self.target.base_url)
                            );
                            let mut h = BTreeMap::new();
                            h.insert("content-type".to_owned(), "application/json".to_owned());
                            response.start(502, h);
                            response.write(Bytes::from(error_body(502, &msg))).await;
                            response.end().await;
                            return;
                        }
                        None => {
                            finished = true;
                            break;
                        }
                    }
                }
            }

            if finished {
                let mut combined = Vec::new();
                for c in &held {
                    combined.extend_from_slice(c);
                }
                if let Ok(body_text) = std::str::from_utf8(&combined)
                    && let Some(translated) =
                        quota_refusal_headers(i64::from(status), &head, body_text, now_epoch_ms())
                {
                    head.extend(translated);
                }
            }

            response.start(status, head);
            response.flush();
            for chunk in held {
                if !chunk.is_empty() {
                    response.write(chunk).await;
                }
            }
            if !finished {
                loop {
                    let frame_res = tokio::select! {
                        biased;
                        () = async {
                            loop {
                                if *abort_rx.borrow_and_update() {
                                    return;
                                }
                                if abort_rx.changed().await.is_err() {
                                    std::future::pending::<()>().await;
                                }
                            }
                        } => {
                            return;
                        }
                        res = body.frame() => res,
                    };
                    match frame_res {
                        Some(Ok(frame)) => {
                            if let Some(data) = frame.into_data().ok()
                                && !data.is_empty()
                            {
                                response.write(data).await;
                            }
                        }
                        Some(Err(_)) => {
                            response.destroy();
                            return;
                        }
                        None => break,
                    }
                }
            }
            response.end().await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::SessionIdentity;
    use agent_shim_net::dial::{DoorDialer, SourcePortRange};
    use agent_shim_net::dns::DoorLookup;
    use agent_shim_net::http_client::{ListenSource, full_body};
    use agent_shim_net::http_server::start_http_server;
    use http::{Method, Response, StatusCode};
    use std::net::Ipv4Addr;
    use std::sync::Mutex;
    use tokio::sync::watch;

    struct CaptureResp {
        status: Mutex<u16>,
        headers: Mutex<BTreeMap<String, String>>,
        body: Mutex<Vec<u8>>,
    }

    impl CaptureResp {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                status: Mutex::new(0),
                headers: Mutex::new(BTreeMap::new()),
                body: Mutex::new(Vec::new()),
            })
        }
    }

    impl RoutedResponse for CaptureResp {
        fn headers_sent(&self) -> bool {
            *self.status.lock().unwrap() != 0
        }
        fn start(&self, status: u16, headers: BTreeMap<String, String>) {
            *self.status.lock().unwrap() = status;
            *self.headers.lock().unwrap() = headers;
        }
        fn flush(&self) {}
        fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.body.lock().unwrap().extend_from_slice(&chunk);
            Box::pin(async {})
        }
        fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
        fn destroy(&self) {}
    }

    #[tokio::test]
    async fn passthrough_strips_prefix_and_synthesizes_unified_429_headers() {
        let server = start_http_server(
            ListenSource::PreferredPort(None),
            None,
            Arc::new(|req, _, _| {
                Box::pin(async move {
                    assert_eq!(req.uri().path(), "/api/anthropic/v1/messages");
                    Response::builder()
                        .status(StatusCode::TOO_MANY_REQUESTS)
                        .header("content-type", "application/json")
                        .body(full_body(
                            r#"{"error":{"message":"Quota exceeded: insufficient balance for five-hour limit, will reset at 2030-01-01 12:00:00","type":"rate_limit_error","code":"1308"}}"#,
                        ))
                        .unwrap()
                })
            }),
        )
        .await
        .unwrap();

        let dialer = Arc::new(DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        ));
        let client = Arc::new(PooledHttpClient::new(dialer));
        let route = create_passthrough_route(
            "provider:z.ai",
            PassthroughTarget {
                base_url: format!("http://127.0.0.1:{}/api/anthropic", server.port()),
                strip_prefix: Some("/providers/z.ai".to_owned()),
                headroom_upstream: Some("http://127.0.0.1:9999".to_owned()),
                subject: "provider z.ai".to_owned(),
                connect_timeout_ms: 2_000,
                could_not_connect: Arc::new(|_| {}),
            },
            client,
        );

        let (_tx, abort) = watch::channel(false);
        let req = RoutedRequest {
            method: Method::POST,
            url: "/providers/z.ai/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(Bytes::new()),
            abort,
            session: SessionIdentity::default(),
            door_scoped: false,
        };
        let resp = CaptureResp::new();
        route
            .serve(req, Arc::clone(&resp) as Arc<dyn RoutedResponse>)
            .await;

        assert_eq!(*resp.status.lock().unwrap(), 429);
        assert_eq!(
            resp.headers
                .lock()
                .unwrap()
                .get("anthropic-ratelimit-unified-representative-claim")
                .map(String::as_str),
            Some("five_hour")
        );
        server.close().await;
    }
}
