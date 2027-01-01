//! Pooled HTTP/HTTPS keep-alive client, non-pooled Unix domain socket HTTP/1.1 client,
//! streaming forwarder, hop-by-hop header filter, and sticky loopback listener helpers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use agent_shim_host::{ParsedWebUrl, canonical_ipv6_literal, parse_web_url, resolve_web_url};
use bytes::Bytes;
use http::header::{
    ACCEPT, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName, HeaderValue, LOCATION,
    USER_AGENT,
};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body::{Body, Frame, SizeHint};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::dial::{DoorDialer, TlsDialOptions};
use crate::error::NetError;
use crate::tap::PassthroughObserver;
use crate::tls::{TlsClientOptions, tls_connector};

/// Default HTTP timeout applied to release metadata/binary fetches (`30s`).
pub const DEFAULT_UPDATE_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum HTTP redirect hops followed by [`fetch_effective_url`] and
/// [`fetch_bytes_following_redirects`].
pub const MAX_HTTP_REDIRECTS: usize = 10;
/// Default maximum response size permitted by [`fetch_bytes_following_redirects`] (`256 MiB`).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

/// Maximum idle time for a pooled keep-alive connection (`POOLED_SOCKET_IDLE_MS = 30s`).
pub const POOLED_SOCKET_IDLE: Duration = Duration::from_secs(30);
/// Maximum idle connections kept per target (`POOLED_SOCKETS_KEPT_IDLE = 2`).
pub const POOLED_SOCKETS_KEPT_IDLE: usize = 2;

const HTTP_BAD_GATEWAY: u16 = 502;
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Boxed HTTP request/response body used throughout `agent-shim-net`.
pub type BoxBody = http_body_util::combinators::BoxBody<Bytes, io::Error>;

/// Creates an empty [`BoxBody`].
#[must_use]
pub fn empty_body() -> BoxBody {
    BoxBody::new(Empty::<Bytes>::new().map_err(|never| match never {}))
}

/// Creates a fixed in-memory [`BoxBody`] from `bytes`.
#[must_use]
pub fn full_body(bytes: impl Into<Bytes>) -> BoxBody {
    BoxBody::new(Full::new(bytes.into()).map_err(|never| match never {}))
}

struct ChannelBody {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, io::Error>>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Wraps a bounded mpsc chunk receiver as a streaming backpressure-aware [`BoxBody`].
#[must_use]
pub fn channel_body(rx: tokio::sync::mpsc::Receiver<Result<Bytes, io::Error>>) -> BoxBody {
    BoxBody::new(ChannelBody { rx })
}

struct DeadlineBody {
    body: BoxBody,
    deadline: Pin<Box<tokio::time::Sleep>>,
    reason: String,
}

impl Body for DeadlineBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.deadline.as_mut().poll(cx).is_ready() {
            let late = io::Error::new(io::ErrorKind::TimedOut, self.reason.clone());
            return Poll::Ready(Some(Err(late)));
        }
        Pin::new(&mut self.body).poll_frame(cx)
    }
}

/// Wraps `body` so that it fails with `reason` when it has not been read to its end by `deadline`.
#[must_use]
pub fn body_by(body: BoxBody, deadline: tokio::time::Instant, reason: String) -> BoxBody {
    BoxBody::new(DeadlineBody {
        body,
        deadline: Box::pin(tokio::time::sleep_until(deadline)),
        reason,
    })
}

/// A streamed body that ends only when its producer says it is complete. When every sender has gone without `ended` having been set, the body fails instead of ending, so the peer sees a truncated response as broken and never as whole.
struct EndedBody {
    chunks: ChannelBody,
    ended: Arc<AtomicBool>,
    on_drop: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Body for EndedBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.chunks).poll_frame(cx) {
            Poll::Ready(None) if !self.ended.swap(true, Ordering::SeqCst) => {
                Poll::Ready(Some(Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the response was cut short",
                ))))
            }
            polled => polled,
        }
    }
}

impl Drop for EndedBody {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

/// A [`channel_body`] that ends only once `ended` is set, and otherwise fails when its senders have gone. `on_drop` runs when nothing reads the body any more, whether it was read to its end or the peer went away.
#[must_use]
pub fn ended_body(
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, io::Error>>,
    ended: Arc<AtomicBool>,
    on_drop: Box<dyn FnOnce() + Send + Sync>,
) -> BoxBody {
    BoxBody::new(EndedBody {
        chunks: ChannelBody { rx },
        ended,
        on_drop: Some(on_drop),
    })
}

struct SegmentsBody {
    segments: VecDeque<Bytes>,
}

impl Body for SegmentsBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        while let Some(seg) = self.segments.pop_front() {
            if !seg.is_empty() {
                return Poll::Ready(Some(Ok(Frame::data(seg))));
            }
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.segments.iter().all(Bytes::is_empty)
    }

    fn size_hint(&self) -> SizeHint {
        let total: u64 = self.segments.iter().map(|s| s.len() as u64).sum();
        SizeHint::with_exact(total)
    }
}

/// Wraps an ordered list of zero-copy [`Bytes`] slices as a streaming [`BoxBody`].
#[must_use]
pub fn segments_body(segments: Vec<Bytes>) -> BoxBody {
    BoxBody::new(SegmentsBody {
        segments: VecDeque::from(segments),
    })
}

/// Reads up to `max_bytes` from `body`, returning `Ok(None)` if the body exceeds `max_bytes`.
///
/// # Errors
///
/// Returns [`NetError::Http`] if polling frames fails.
pub async fn collect_body_bounded(
    mut body: BoxBody,
    max_bytes: usize,
) -> Result<Option<Bytes>, NetError> {
    let mut chunks = Vec::new();
    let mut total = 0usize;
    while let Some(res) = body.frame().await {
        let frame = res.map_err(|err| NetError::Http(err.to_string()))?;
        if let Some(data) = frame.data_ref() {
            total = total.saturating_add(data.len());
            if total > max_bytes {
                // Drain remainder without retaining memory so the caller can deliver 413 cleanly.
                while let Some(next) = body.frame().await {
                    if next.is_err() {
                        break;
                    }
                }
                return Ok(None);
            }
            chunks.extend_from_slice(data);
        }
    }
    Ok(Some(Bytes::from(chunks)))
}

/// Strips hop-by-hop headers (plus any header named in `Connection`, per RFC 9110 §7.6.1).
#[must_use]
pub fn forwardable_headers(headers: &HeaderMap) -> HeaderMap {
    let mut connection_tokens = BTreeSet::new();
    for value in headers.get_all(CONNECTION) {
        if let Ok(text) = value.to_str() {
            for token in text.split(',') {
                let lowered = token.trim().to_ascii_lowercase();
                if !lowered.is_empty() {
                    connection_tokens.insert(lowered);
                }
            }
        }
    }
    let mut out = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let lower = name.as_str();
        if HOP_BY_HOP.contains(&lower) || connection_tokens.contains(lower) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Target server descriptor for [`PooledHttpClient`] and `connect`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HttpTarget {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub servername: Option<String>,
    pub extra_ca_pems: Vec<String>,
    pub ca_only: bool,
    pub reject_unauthorized: bool,
}

impl HttpTarget {
    #[must_use]
    pub fn https(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            tls: true,
            servername: None,
            extra_ca_pems: Vec::new(),
            ca_only: false,
            reject_unauthorized: true,
        }
    }

    #[must_use]
    pub fn http(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            tls: false,
            servername: None,
            extra_ca_pems: Vec::new(),
            ca_only: false,
            reject_unauthorized: true,
        }
    }
}

pub trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> AsyncReadWrite for T {}
pub type BoxedStream = Pin<Box<dyn AsyncReadWrite + Send>>;

struct IdleConn {
    sender: http1::SendRequest<BoxBody>,
    last_used: Instant,
}

type PoolMap = Arc<Mutex<BTreeMap<HttpTarget, VecDeque<IdleConn>>>>;

/// Pooled HTTP/1.1 client over [`DoorDialer`] (reserved source ports + DNS bypass for names,
/// ephemeral ports for IP literals), keeping at most 2 idle sockets per target for up to 30 seconds.
#[derive(Clone)]
pub struct PooledHttpClient {
    dialer: Arc<DoorDialer>,
    pool: PoolMap,
}

impl std::fmt::Debug for PooledHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledHttpClient").finish_non_exhaustive()
    }
}

impl PooledHttpClient {
    /// Creates a new pooled HTTP client backed by `dialer`.
    #[must_use]
    pub fn new(dialer: Arc<DoorDialer>) -> Self {
        Self {
            dialer,
            pool: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    #[must_use]
    pub fn dialer(&self) -> &Arc<DoorDialer> {
        &self.dialer
    }

    /// Sends an HTTP/1.1 request to `target`, reusing an idle keep-alive connection when
    /// available and returning it once the response stream finishes.
    ///
    /// # Errors
    ///
    /// Returns [`NetError`] on dial, TLS handshake, HTTP handshake, or request write failure.
    pub async fn send(
        &self,
        target: &HttpTarget,
        req: Request<BoxBody>,
    ) -> Result<Response<BoxBody>, NetError> {
        let mut sender = self.checkout_or_connect(target).await?;
        sender
            .ready()
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;
        let prepared = prepare_outbound_request(target, req);
        let resp = sender
            .send_request(prepared)
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;

        let (parts, incoming) = resp.into_parts();
        let body = BoxBody::new(PooledReturnBody {
            inner: incoming,
            sender: Some(sender),
            target: target.clone(),
            pool: Arc::clone(&self.pool),
            rt_handle: tokio::runtime::Handle::current(),
            eof: false,
        });
        Ok(Response::from_parts(parts, body))
    }

    /// Like [`PooledHttpClient::send`], but applies `connect_timeout` strictly to acquiring or
    /// opening the TCP/TLS connection, never to waiting for the upstream response headers/stream.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Dial`] on connect timeout or [`NetError`] on transport failure.
    pub async fn send_with_connect_timeout(
        &self,
        target: &HttpTarget,
        req: Request<BoxBody>,
        connect_timeout: Duration,
    ) -> Result<Response<BoxBody>, NetError> {
        let mut sender =
            match tokio::time::timeout(connect_timeout, self.checkout_or_connect(target)).await {
                Ok(res) => res?,
                Err(_) => {
                    return Err(NetError::Dial(format!(
                        "no connection within {}ms",
                        connect_timeout.as_millis()
                    )));
                }
            };
        sender
            .ready()
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;
        let prepared = prepare_outbound_request(target, req);
        let resp = sender
            .send_request(prepared)
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;

        let (parts, incoming) = resp.into_parts();
        let body = BoxBody::new(PooledReturnBody {
            inner: incoming,
            sender: Some(sender),
            target: target.clone(),
            pool: Arc::clone(&self.pool),
            rt_handle: tokio::runtime::Handle::current(),
            eof: false,
        });
        Ok(Response::from_parts(parts, body))
    }

    /// Convenience helper sending an in-memory request and collecting the response body.
    ///
    /// # Errors
    ///
    /// Returns [`NetError`] if transport or body reading fails.
    pub async fn send_bytes(
        &self,
        target: &HttpTarget,
        method: Method,
        path_and_query: &str,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap, Bytes), NetError> {
        let uri: Uri = path_and_query
            .parse()
            .map_err(|err| NetError::InvalidInput(format!("invalid request URI: {err}")))?;
        let req_body = if body.is_empty() {
            empty_body()
        } else {
            full_body(body)
        };
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            if let Some(name) = k {
                builder = builder.header(name, v);
            }
        }
        let req = builder
            .body(req_body)
            .map_err(|err| NetError::InvalidInput(err.to_string()))?;
        let resp = self.send(target, req).await?;
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let collected = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| NetError::Http(err.to_string()))?
            .to_bytes();
        Ok((status, resp_headers, collected))
    }

    /// Streams `req` through to `target` without buffering bodies (unless caller gives a
    /// pre-buffered [`BoxBody`]), firing additive observer hooks and answering 502 Bad Gateway
    /// if the upstream cannot be reached.
    pub async fn forward_streaming(
        &self,
        target: &HttpTarget,
        req: Request<BoxBody>,
        observer: Option<Arc<dyn PassthroughObserver>>,
    ) -> Response<BoxBody> {
        let (mut parts, body) = req.into_parts();
        parts.headers = forwardable_headers(&parts.headers);
        let observed_req_body = if let Some(ref obs) = observer {
            BoxBody::new(ObservedRequestBody {
                inner: body,
                observer: Arc::clone(obs),
                ended: false,
            })
        } else {
            body
        };
        let req = Request::from_parts(parts, observed_req_body);

        match self.send(target, req).await {
            Ok(resp) => {
                let (mut r_parts, r_body) = resp.into_parts();
                let status = r_parts.status.as_u16();
                if let Some(ref obs) = observer {
                    obs.on_response(status, &r_parts.headers);
                }
                r_parts.headers = forwardable_headers(&r_parts.headers);
                let out_body = if let Some(obs) = observer {
                    BoxBody::new(ObservedResponseBody {
                        inner: r_body,
                        observer: obs,
                        ended: AtomicBool::new(false),
                    })
                } else {
                    r_body
                };
                Response::from_parts(r_parts, out_body)
            }
            Err(err) => {
                if let Some(obs) = observer {
                    obs.on_end();
                }
                let text = format!("agent-shim headroom: upstream unreachable ({err})");
                let len = text.len().to_string();
                let mut builder = Response::builder()
                    .status(HTTP_BAD_GATEWAY)
                    .header(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
                if let Ok(v) = HeaderValue::from_str(&len) {
                    builder = builder.header(CONTENT_LENGTH, v);
                }
                builder
                    .body(full_body(text))
                    .unwrap_or_else(|_| Response::new(empty_body()))
            }
        }
    }

    async fn take_idle(&self, target: &HttpTarget) -> Option<http1::SendRequest<BoxBody>> {
        let now = Instant::now();
        let mut pool = self.pool.lock().await;
        let queue = pool.get_mut(target)?;
        while let Some(front) = queue.front() {
            if now.saturating_duration_since(front.last_used) > POOLED_SOCKET_IDLE
                || front.sender.is_closed()
            {
                queue.pop_front();
            } else {
                break;
            }
        }
        while let Some(mut idle) = queue.pop_front() {
            if idle.sender.try_send_ready() {
                return Some(idle.sender);
            }
        }
        None
    }

    async fn checkout_or_connect(
        &self,
        target: &HttpTarget,
    ) -> Result<http1::SendRequest<BoxBody>, NetError> {
        if let Some(sender) = self.take_idle(target).await {
            return Ok(sender);
        }
        let stream: BoxedStream = if target.tls {
            let tls = self
                .dialer
                .dial_tls(
                    &target.host,
                    target.port,
                    &TlsDialOptions {
                        servername: target.servername.clone(),
                        alpn_protocols: Vec::new(),
                        extra_ca_pems: target.extra_ca_pems.clone(),
                        ca_only: target.ca_only,
                        reject_unauthorized: target.reject_unauthorized,
                    },
                )
                .await?;
            Box::pin(tls)
        } else {
            Box::pin(self.dialer.dial_tcp(&target.host, target.port).await?)
        };
        let (sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }
}

trait TryReadyExt {
    fn try_send_ready(&mut self) -> bool;
}

impl TryReadyExt for http1::SendRequest<BoxBody> {
    fn try_send_ready(&mut self) -> bool {
        !self.is_closed()
    }
}

fn prepare_outbound_request(target: &HttpTarget, mut req: Request<BoxBody>) -> Request<BoxBody> {
    let origin_form = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), ToString::to_string);
    if let Ok(uri) = origin_form.parse::<Uri>() {
        *req.uri_mut() = uri;
    }
    if !req.headers().contains_key(HOST) {
        let base_host = target.servername.as_deref().unwrap_or(&target.host);
        let formatted_host = if base_host.contains(':') && !base_host.starts_with('[') {
            format!("[{base_host}]")
        } else {
            base_host.to_owned()
        };
        let default_port = if target.tls { 443 } else { 80 };
        let host_val = if target.port == default_port {
            formatted_host
        } else {
            format!("{formatted_host}:{}", target.port)
        };
        if let Ok(val) = HeaderValue::from_str(&host_val) {
            req.headers_mut().insert(HOST, val);
        }
    }
    req
}

struct PooledReturnBody {
    inner: Incoming,
    sender: Option<http1::SendRequest<BoxBody>>,
    target: HttpTarget,
    pool: PoolMap,
    rt_handle: tokio::runtime::Handle,
    eof: bool,
}

impl PooledReturnBody {
    fn return_sender(&mut self) {
        let Some(sender) = self.sender.take() else {
            return;
        };
        if sender.is_closed() || !self.eof {
            return;
        }
        let target = self.target.clone();
        let pool = Arc::clone(&self.pool);
        self.rt_handle.spawn(async move {
            let mut guard = pool.lock().await;
            let now = Instant::now();
            let queue = guard.entry(target).or_default();
            while queue.len() >= POOLED_SOCKETS_KEPT_IDLE {
                queue.pop_front();
            }
            queue.push_back(IdleConn {
                sender,
                last_used: now,
            });
        });
    }
}

impl Drop for PooledReturnBody {
    fn drop(&mut self) {
        self.return_sender();
    }
}

impl Body for PooledReturnBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(None) => {
                self.eof = true;
                self.return_sender();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(io::Error::other(err)))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

struct ObservedRequestBody {
    inner: BoxBody,
    observer: Arc<dyn PassthroughObserver>,
    ended: bool,
}

impl Body for ObservedRequestBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    self.observer.on_request_chunk(data);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(None) => {
                if !self.ended {
                    self.ended = true;
                    self.observer.on_request_end();
                }
                Poll::Ready(None)
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

struct ObservedResponseBody {
    inner: BoxBody,
    observer: Arc<dyn PassthroughObserver>,
    ended: AtomicBool,
}

impl ObservedResponseBody {
    fn finish(&self) {
        if !self.ended.swap(true, Ordering::SeqCst) {
            self.observer.on_end();
        }
    }
}

impl Drop for ObservedResponseBody {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Body for ObservedResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    self.observer.on_response_chunk(data);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(None) => {
                self.finish();
                Poll::Ready(None)
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Sends a single HTTP/1.1 request over a fresh (non-pooled) Unix domain socket connection matching `HOP_AGENT` (`keepAlive: false`).
///
/// # Errors
///
/// Returns [`NetError`] on socket connect, handshake, or request failure.
#[cfg(unix)]
pub async fn send_uds(
    socket_path: &Path,
    mut req: Request<BoxBody>,
) -> Result<Response<BoxBody>, NetError> {
    let stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .map_err(NetError::Io)?;
    if !req.headers().contains_key(HOST) {
        req.headers_mut()
            .insert(HOST, HeaderValue::from_static("localhost"));
    }
    let origin_form = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), ToString::to_string);
    if let Ok(uri) = origin_form.parse::<Uri>() {
        *req.uri_mut() = uri;
    }
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| NetError::Http(err.to_string()))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .ready()
        .await
        .map_err(|err| NetError::Http(err.to_string()))?;
    let resp = sender
        .send_request(req)
        .await
        .map_err(|err| NetError::Http(err.to_string()))?;
    let (parts, incoming) = resp.into_parts();
    Ok(Response::from_parts(
        parts,
        BoxBody::new(incoming.map_err(io::Error::other)),
    ))
}

/// How a loopback TCP listener obtains its listening socket (bind preferred port or adopt
/// a handed-over OS socket from a predecessor door).
#[derive(Debug)]
pub enum ListenSource {
    PreferredPort(Option<u16>),
    Inherit(std::net::TcpListener),
}

/// Binds `127.0.0.1` cleanly (trying `preferred` up to `max_attempts` before falling back
/// to an ephemeral port) or converts an inherited `std::net::TcpListener` into Tokio immediately.
///
/// # Errors
///
/// Returns any underlying socket bind or conversion error.
pub async fn bind_loopback_sticky(
    source: ListenSource,
    max_attempts: usize,
    retry_delay: Duration,
) -> io::Result<TcpListener> {
    match source {
        ListenSource::Inherit(std_listener) => {
            std_listener.set_nonblocking(true)?;
            TcpListener::from_std(std_listener)
        }
        ListenSource::PreferredPort(None) => {
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await
        }
        ListenSource::PreferredPort(Some(preferred)) => {
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), preferred);
            let attempts = max_attempts.max(1);
            for attempt in 1..=attempts {
                match TcpListener::bind(addr).await {
                    Ok(listener) => return Ok(listener),
                    Err(_) if attempt < attempts => {
                        tokio::time::sleep(retry_delay).await;
                    }
                    Err(_) => break,
                }
            }
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await
        }
    }
}

/// Normalizes a header name from a string cleanly if valid.
#[must_use]
pub fn parse_header_name(name: &str) -> Option<HeaderName> {
    HeaderName::from_bytes(name.as_bytes()).ok()
}

/// Opens a raw [`TcpStream`] or TLS [`tokio_rustls::client::TlsStream<TcpStream>`] boxed stream
/// to `target` via `dialer`.
///
/// # Errors
///
/// Returns [`NetError`] if TCP connect or TLS handshake fails.
pub async fn dial_http_target_stream(
    dialer: &DoorDialer,
    target: &HttpTarget,
    alpn_protocols: Vec<Vec<u8>>,
) -> Result<BoxedStream, NetError> {
    if target.tls {
        let tls = dialer
            .dial_tls(
                &target.host,
                target.port,
                &TlsDialOptions {
                    servername: target.servername.clone(),
                    alpn_protocols,
                    extra_ca_pems: target.extra_ca_pems.clone(),
                    ca_only: target.ca_only,
                    reject_unauthorized: target.reject_unauthorized,
                },
            )
            .await?;
        Ok(Box::pin(tls))
    } else {
        let tcp = dialer.dial_tcp(&target.host, target.port).await?;
        Ok(Box::pin(tcp))
    }
}

fn public_host_header(parsed: &ParsedWebUrl) -> String {
    let base = if parsed.dial_host.contains(':') {
        let canon =
            canonical_ipv6_literal(&parsed.dial_host).unwrap_or_else(|| parsed.dial_host.clone());
        format!("[{canon}]")
    } else {
        parsed.dial_host.clone()
    };
    let default_port = if parsed.protocol == "https:" { 443 } else { 80 };
    if parsed.effective_port == default_port {
        base
    } else {
        format!("{base}:{}", parsed.effective_port)
    }
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

async fn send_public_get_once(
    parsed: &ParsedWebUrl,
    user_agent: &str,
    timeout: Duration,
) -> Result<Response<Incoming>, NetError> {
    if parsed.protocol != "http:" && parsed.protocol != "https:" {
        return Err(NetError::InvalidInput(format!(
            "unsupported URL scheme \"{}\" (expected http: or https:)",
            parsed.protocol
        )));
    }
    if parsed.dial_host.is_empty() || parsed.effective_port == 0 {
        return Err(NetError::InvalidInput(format!(
            "URL missing host or port: {}",
            parsed.href
        )));
    }

    let host_owned = parsed.dial_host.clone();
    let port = parsed.effective_port;
    let is_tls = parsed.protocol == "https:";
    let path_and_query = if parsed.path_and_query.is_empty() {
        "/"
    } else {
        &parsed.path_and_query
    };
    let uri: Uri = path_and_query
        .parse()
        .map_err(|err| NetError::InvalidInput(format!("invalid request path: {err}")))?;
    let host_header = HeaderValue::from_str(&public_host_header(parsed))
        .map_err(|err| NetError::InvalidInput(format!("invalid Host header: {err}")))?;
    let ua_header = HeaderValue::from_str(user_agent)
        .map_err(|err| NetError::InvalidInput(format!("invalid User-Agent header: {err}")))?;

    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(HOST, host_header)
        .header(USER_AGENT, ua_header)
        .header(ACCEPT, HeaderValue::from_static("*/*"))
        .header(CONNECTION, HeaderValue::from_static("close"))
        .body(empty_body())
        .map_err(|err| NetError::InvalidInput(err.to_string()))?;

    let fut = async {
        let mut addrs = tokio::net::lookup_host((&host_owned[..], port))
            .await
            .map_err(|err| NetError::Dial(format!("DNS lookup for {host_owned} failed: {err}")))?;
        let mut last_err = None;
        let mut connected = None;
        for addr in addrs.by_ref() {
            match TcpStream::connect(addr).await {
                Ok(sock) => {
                    connected = Some(sock);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let tcp = match connected {
            Some(s) => s,
            None => {
                let reason = last_err.map_or_else(
                    || format!("no addresses resolved for {host_owned}:{port}"),
                    |e| e.to_string(),
                );
                return Err(NetError::Dial(format!(
                    "connect to {host_owned}:{port} failed: {reason}"
                )));
            }
        };

        let stream: BoxedStream = if is_tls {
            let connector = tls_connector(&TlsClientOptions::default())?;
            let server_name = ServerName::try_from(host_owned.clone())
                .map_err(|_| NetError::Tls(format!("invalid TLS server name: {host_owned}")))?;
            let tls = connector.connect(server_name, tcp).await.map_err(|err| {
                NetError::Tls(format!("TLS handshake with {host_owned} failed: {err}"))
            })?;
            Box::pin(tls)
        } else {
            Box::pin(tcp)
        };

        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        sender
            .ready()
            .await
            .map_err(|err| NetError::Http(err.to_string()))?;
        sender
            .send_request(req)
            .await
            .map_err(|err| NetError::Http(err.to_string()))
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| NetError::Http(format!("HTTP request to {} timed out", parsed.href)))?
}

async fn follow_redirects_to_ok(
    url: &str,
    user_agent: &str,
    timeout: Duration,
) -> Result<(String, Response<Incoming>, Instant), NetError> {
    let deadline = Instant::now() + timeout;
    let mut current =
        parse_web_url(url).ok_or_else(|| NetError::InvalidInput(format!("invalid URL: {url}")))?;

    for hop in 0..=MAX_HTTP_REDIRECTS {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| NetError::Http(format!("HTTP request to {url} timed out")))?;
        let resp = send_public_get_once(&current, user_agent, remaining).await?;
        let status = resp.status();
        if is_redirect_status(status) {
            if hop >= MAX_HTTP_REDIRECTS {
                return Err(NetError::Http(format!(
                    "too many redirects (>{MAX_HTTP_REDIRECTS}) fetching {url}"
                )));
            }
            let location = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    NetError::Http(format!(
                        "redirect HTTP {} without Location header for {}",
                        status.as_u16(),
                        current.href
                    ))
                })?;
            current = resolve_web_url(&current.href, location).ok_or_else(|| {
                NetError::Http(format!(
                    "invalid redirect Location \"{location}\" from {}",
                    current.href
                ))
            })?;
            continue;
        }
        if !status.is_success() {
            return Err(NetError::Http(format!("HTTP {}", status.as_u16())));
        }
        return Ok((current.href, resp, deadline));
    }

    Err(NetError::Http(format!("too many redirects fetching {url}")))
}

/// Resolves `url` across HTTP/HTTPS redirects (up to [`MAX_HTTP_REDIRECTS`]) without buffering
/// the final response body, returning the landed effective URL on any `2xx` status.
///
/// # Errors
///
/// Returns [`NetError`] on invalid URL, network/TLS error, redirect overflow, timeout, or non-2xx status.
pub async fn fetch_effective_url(
    url: &str,
    user_agent: &str,
    timeout: Duration,
) -> Result<String, NetError> {
    let (final_url, resp, _deadline) = follow_redirects_to_ok(url, user_agent, timeout).await?;
    drop(resp);
    Ok(final_url)
}

/// Downloads `url` across HTTP/HTTPS redirects (up to [`MAX_HTTP_REDIRECTS`]) into memory,
/// enforcing `max_bytes` and returning `(effective_url, bytes)`.
///
/// # Errors
///
/// Returns [`NetError`] on invalid URL, network/TLS error, redirect overflow, timeout, body overflow, or non-2xx status.
pub async fn fetch_bytes_following_redirects(
    url: &str,
    user_agent: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<(String, Vec<u8>), NetError> {
    let (final_url, resp, deadline) = follow_redirects_to_ok(url, user_agent, timeout).await?;
    let mut body = resp.into_body();
    let mut out = Vec::new();
    let read_fut = async {
        while let Some(frame_res) = body.frame().await {
            let frame = frame_res.map_err(|err| NetError::Http(err.to_string()))?;
            if let Some(data) = frame.data_ref() {
                if out.len().saturating_add(data.len()) > max_bytes {
                    return Err(NetError::Http(format!(
                        "download exceeded maximum allowed size of {max_bytes} bytes"
                    )));
                }
                out.extend_from_slice(data);
            }
        }
        Ok(())
    };
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| NetError::Http(format!("download of {final_url} timed out")))?;
    tokio::time::timeout(remaining, read_fut)
        .await
        .map_err(|_| NetError::Http(format!("download of {final_url} timed out")))??;
    Ok((final_url, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dial::SourcePortRange;
    use crate::dns::DoorLookup;
    use crate::tls::server_config_for_leaf;
    use crate::x509::{generate_ca, mint_leaf, now_unix_secs};
    use hyper::server::conn::http1 as server_http1;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use std::sync::atomic::AtomicUsize;
    use tokio_rustls::TlsAcceptor;

    #[test]
    fn forwardable_headers_strips_hop_by_hop_and_connection_named_headers() {
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("application/json"));
        h.insert(
            "connection",
            HeaderValue::from_static("keep-alive, x-custom-hop"),
        );
        h.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        h.insert("x-custom-hop", HeaderValue::from_static("drop-me"));
        h.insert("proxy-authorization", HeaderValue::from_static("Basic abc"));
        h.insert("x-keep", HeaderValue::from_static("yes"));

        let cleaned = forwardable_headers(&h);
        assert!(cleaned.get("content-type").is_some());
        assert!(cleaned.get("x-keep").is_some());
        assert!(cleaned.get("connection").is_none());
        assert!(cleaned.get("keep-alive").is_none());
        assert!(cleaned.get("x-custom-hop").is_none());
        assert!(cleaned.get("proxy-authorization").is_none());
    }

    #[tokio::test]
    async fn pooled_client_reuses_keep_alive_https_connection() {
        let now = now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let leaf = mint_leaf(&ca, &["127.0.0.1"], now).unwrap();
        let acceptor = TlsAcceptor::from(server_config_for_leaf(&leaf, &[]).unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_ref = Arc::clone(&accepted);

        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                accepted_ref.fetch_add(1, Ordering::SeqCst);
                let acc = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acc.accept(sock).await {
                        let _ = server_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(tls),
                                service_fn(|_req: Request<Incoming>| async {
                                    Ok::<_, Infallible>(Response::new(full_body("ok")))
                                }),
                            )
                            .await;
                    }
                });
            }
        });

        let dialer = Arc::new(DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        ));
        let client = PooledHttpClient::new(dialer);
        let mut target = HttpTarget::https("127.0.0.1", port);
        target.ca_only = true;
        target.extra_ca_pems = vec![ca.cert_pem];

        for _ in 0..2 {
            let (status, _, body) = client
                .send_bytes(
                    &target,
                    Method::GET,
                    "/ping",
                    HeaderMap::new(),
                    Bytes::new(),
                )
                .await
                .unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
            tokio::task::yield_now().await;
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn send_uds_speaks_http1_over_unix_domain_socket() {
        let dir = std::env::temp_dir().join(format!(
            "agent-shim-uds-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("headroom.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = server_http1::Builder::new()
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(|req: Request<Incoming>| async move {
                        let path = req.uri().path().to_owned();
                        Ok::<_, Infallible>(Response::new(full_body(format!(
                            "{{\"ready\":true,\"path\":\"{path}\"}}"
                        ))))
                    }),
                )
                .await;
        });

        let req = Request::builder()
            .method(Method::GET)
            .uri("/health")
            .body(empty_body())
            .unwrap();
        let resp = send_uds(&sock_path, req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), br#"{"ready":true,"path":"/health"}"#);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn public_fetch_follows_redirects_enforces_limit_size_and_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = server_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(sock),
                            service_fn(move |req: Request<Incoming>| async move {
                                let path = req.uri().path().to_owned();
                                let resp = match path.as_str() {
                                    "/latest" => Response::builder()
                                        .status(StatusCode::FOUND)
                                        .header(LOCATION, "/rel/tag/v19.0.0")
                                        .body(empty_body())
                                        .unwrap(),
                                    "/rel/tag/v19.0.0" => Response::builder()
                                        .status(StatusCode::TEMPORARY_REDIRECT)
                                        .header(
                                            LOCATION,
                                            format!("http://127.0.0.1:{port}/download/v19.0.0"),
                                        )
                                        .body(empty_body())
                                        .unwrap(),
                                    "/download/v19.0.0" => Response::builder()
                                        .status(StatusCode::OK)
                                        .body(full_body("payload-bytes-123"))
                                        .unwrap(),
                                    "/missing" => Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .body(empty_body())
                                        .unwrap(),
                                    p if p.starts_with("/loop/") => {
                                        let n: usize =
                                            p.trim_start_matches("/loop/").parse().unwrap_or(0);
                                        Response::builder()
                                            .status(StatusCode::FOUND)
                                            .header(LOCATION, format!("/loop/{}", n + 1))
                                            .body(empty_body())
                                            .unwrap()
                                    }
                                    _ => Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .body(empty_body())
                                        .unwrap(),
                                };
                                Ok::<_, Infallible>(resp)
                            }),
                        )
                        .await;
                });
            }
        });

        let eff = fetch_effective_url(
            &format!("http://127.0.0.1:{port}/latest"),
            "agent-shim-test",
            DEFAULT_UPDATE_HTTP_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(eff, format!("http://127.0.0.1:{port}/download/v19.0.0"));

        let (final_url, bytes) = fetch_bytes_following_redirects(
            &format!("http://127.0.0.1:{port}/latest"),
            "agent-shim-test",
            DEFAULT_UPDATE_HTTP_TIMEOUT,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(
            final_url,
            format!("http://127.0.0.1:{port}/download/v19.0.0")
        );
        assert_eq!(bytes, b"payload-bytes-123");

        let err_404 = fetch_effective_url(
            &format!("http://127.0.0.1:{port}/missing"),
            "agent-shim-test",
            DEFAULT_UPDATE_HTTP_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(err_404.to_string().contains("HTTP 404"));

        let err_loop = fetch_effective_url(
            &format!("http://127.0.0.1:{port}/loop/0"),
            "agent-shim-test",
            DEFAULT_UPDATE_HTTP_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(err_loop.to_string().contains("too many redirects"));

        let err_size = fetch_bytes_following_redirects(
            &format!("http://127.0.0.1:{port}/download/v19.0.0"),
            "agent-shim-test",
            DEFAULT_UPDATE_HTTP_TIMEOUT,
            4,
        )
        .await
        .unwrap_err();
        assert!(err_size.to_string().contains("maximum allowed size"));
    }
}
