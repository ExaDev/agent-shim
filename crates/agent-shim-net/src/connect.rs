//! Multi-mode CONNECT proxy, TLS MITM, ALPN-mirrored byte tap, verbatim WebSocket upgrade splicer, and fail-closed transparent SNI listener.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_shim_host::canonical_request_target;
use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_LENGTH, HOST, HeaderName, HeaderValue, UPGRADE};
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify, oneshot, watch};

use crate::accept::accepted;
use crate::authority::{DialAuthority, parse_dial_authority};
use crate::dial::DoorDialer;
use crate::error::NetError;
use crate::http_client::{
    BoxBody, HttpTarget, ListenSource, PooledHttpClient, bind_loopback_sticky,
    dial_http_target_stream, empty_body, forwardable_headers,
};
use crate::prefixed_io::PrefixedIo;
use crate::tap::{ConnectCapture, PassthroughObserver, StreamTap, pump_bidirectional};
use crate::tls::{sni_tls_acceptor, tls_acceptor_for_leaf};
use crate::x509::LeafCache;

pub use agent_shim_core::launcher_core::flags::{
    AUTH_HEADER, CONNECT_CONNECTOR_PROXY_HOST, CONNECT_INTERCEPT_HOST, CONNECT_INTERCEPT_HOSTS,
    CONNECT_PROXY_REALM, CONNECT_PROXY_USER, CONNECT_TAP_HOSTS, HTTP_BAD_GATEWAY, HTTPS_PORT,
    ROUTED_PATH_PREFIX, SELF_HOSTED_HEADER, capability_from_proxy_authorization,
    is_live_capability,
};

/// Largest CONNECT request head accepted before refusing with `431 Request Header Fields Too Large`.
pub const MAX_CONNECT_HEAD_BYTES: usize = 8192;
/// `x-agent-shim-refusal` header value for tunnels blocked by self-hosted Remote Control mode.
pub const SELF_HOSTED_TUNNEL_REFUSAL: &str = "self-hosted-remote-control";
/// ALPN protocols advertised by tap-host TLS acceptors (`platform.claude.com`).
pub const TAP_ALPN_PROTOCOLS: &[&[u8]] = &[b"h2", b"http/1.1"];

const REFUSAL_HEADER: &str = "x-agent-shim-refusal";
const HEAD_TERMINATOR: &[u8; 4] = b"\r\n\r\n";

/// Production and test-configurable limits for the CONNECT surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectLimits {
    pub head_deadline: Duration,
    pub max_pending_heads: usize,
    pub max_tunnels: usize,
    pub revalidate_interval: Duration,
}

impl ConnectLimits {
    #[must_use]
    pub const fn production() -> Self {
        Self {
            head_deadline: Duration::from_secs(10),
            max_pending_heads: 64,
            max_tunnels: 1024,
            revalidate_interval: Duration::from_millis(2_000),
        }
    }
}

/// Whether `host` is in `intercept_hosts`.
#[must_use]
pub fn is_intercepted_host(host: &str, intercept_hosts: &[String]) -> bool {
    intercept_hosts.iter().any(|h| h == host)
}

/// Whether `path` on the routed intercept host enters the frontdoor pipeline (`/v1/`).
#[must_use]
pub fn served_by_pipeline(path: Option<&str>) -> bool {
    path.is_some_and(|p| p.starts_with(ROUTED_PATH_PREFIX))
}

/// Response from [`ConnectLocalSurface::serve`].
pub enum LocalSurfaceOutcome {
    Served(Response<BoxBody>),
    Pass(Request<BoxBody>),
}

/// Self-hosted Remote Control local answer surface hook.
pub trait ConnectLocalSurface: Send + Sync {
    fn owns_launch(&self, capability: &str) -> bool;
    fn owns_peer(
        &self,
        peer_port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>>;
    fn mint_generation(&self) -> String;
    fn serve(
        &self,
        host: &str,
        req: Request<BoxBody>,
    ) -> Pin<Box<dyn Future<Output = LocalSurfaceOutcome> + Send + '_>>;
}

/// Result of consulting `rewrite_forwarded_authorization` before routing or piping upstream.
pub enum ForwardRewriteOutcome {
    Pass(Request<BoxBody>),
    Rewrite {
        authorization: String,
        target: String,
        req: Request<BoxBody>,
    },
    Answer(Response<BoxBody>),
}

/// Answers whether a live launch holds a capability.
pub type LiveCapabilityFn = Arc<dyn Fn(&str) -> Result<bool, String> + Send + Sync>;

pub type ServeRoutedFn = Arc<
    dyn Fn(Request<BoxBody>) -> Pin<Box<dyn Future<Output = Response<BoxBody>> + Send>>
        + Send
        + Sync,
>;

pub type RewriteForwardedFn = Arc<
    dyn Fn(
            String,
            Request<BoxBody>,
            Option<String>,
        ) -> Pin<Box<dyn Future<Output = ForwardRewriteOutcome> + Send>>
        + Send
        + Sync,
>;

/// Diagnostic log sink invoked by [`start_connect_server`].
pub type ConnectLogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Configuration for starting the multi-mode CONNECT / MITM / tap / SNI server.
pub struct ConnectServerConfig {
    pub intercept_hosts: Vec<String>,
    pub routed_host: String,
    pub tap_hosts: Vec<String>,
    pub leaf_cache: Arc<LeafCache>,
    pub dialer: Arc<DoorDialer>,
    pub http_client: Arc<PooledHttpClient>,
    pub upstream_for: Arc<dyn Fn(&str) -> HttpTarget + Send + Sync>,
    /// Whether a live launch holds the capability, or why that cannot be told just now.
    pub is_live_capability: LiveCapabilityFn,
    pub serve_routed: ServeRoutedFn,
    pub rewrite_forwarded_authorization: Option<RewriteForwardedFn>,
    pub local_surface: Option<Arc<dyn ConnectLocalSurface>>,
    pub capture: Option<Arc<dyn ConnectCapture>>,
    pub transparent_source: Option<ListenSource>,
    pub transparent_capability: Option<String>,
    pub limits: ConnectLimits,
    pub log: Option<ConnectLogFn>,
}

/// Pure parsed representation of an HTTP CONNECT request head (without the body/trailing bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectHeadDecision {
    Unauthorized,
    BadRequest {
        refusal: Option<String>,
    },
    Authorized {
        capability: String,
        target: DialAuthority,
    },
}

/// Extracts a single `Proxy-Authorization` header value (`None` when missing or duplicated).
#[must_use]
pub fn proxy_authorization_of(head: &str) -> Option<&str> {
    let mut found = None;
    for line in head.split("\r\n").skip(1) {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("proxy-authorization") {
            if found.is_some() {
                return None;
            }
            found = Some(val);
        }
    }
    found
}

/// Validates and parses a received CONNECT head text into an authorization/routing decision.
#[must_use]
pub fn parse_connect_head_text(head: &str, is_live: &dyn Fn(&str) -> bool) -> ConnectHeadDecision {
    let Some(cred) = proxy_authorization_of(head) else {
        return ConnectHeadDecision::Unauthorized;
    };
    let Some(capability) = capability_from_proxy_authorization(cred) else {
        return ConnectHeadDecision::Unauthorized;
    };
    if !is_live(&capability) {
        return ConnectHeadDecision::Unauthorized;
    }
    let request_line = head.split("\r\n").next().unwrap_or("");
    let parts: Vec<&str> = request_line.split(' ').collect();
    if parts.len() != 3 || !parts[0].eq_ignore_ascii_case("CONNECT") {
        return ConnectHeadDecision::BadRequest { refusal: None };
    }
    match parse_dial_authority(parts[1], HTTPS_PORT) {
        Ok(target) => ConnectHeadDecision::Authorized { capability, target },
        Err(refusal) => ConnectHeadDecision::BadRequest {
            refusal: Some(refusal.refusal),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionKind {
    Blind,
    Terminated,
}

#[derive(Clone)]
struct ConnectionControl {
    kind: ConnectionKind,
    capability: String,
    cancel_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

#[derive(Default)]
struct LedgerState {
    next_id: u64,
    pending: VecDeque<(u64, oneshot::Sender<()>)>,
    authenticated: HashMap<u64, ConnectionControl>,
    redirected: HashMap<u64, oneshot::Sender<()>>,
    live_count: usize,
    tunnels_count: usize,
    retiring: bool,
}

struct ConnectionLedger {
    limits: ConnectLimits,
    state: Mutex<LedgerState>,
    all_closed: Notify,
}

impl ConnectionLedger {
    fn new(limits: ConnectLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(LedgerState::default()),
            all_closed: Notify::new(),
        }
    }

    async fn register_pending(&self) -> (u64, oneshot::Receiver<()>, Option<oneshot::Sender<()>>) {
        let (tx, rx) = oneshot::channel();
        let mut st = self.state.lock().await;
        st.next_id += 1;
        let id = st.next_id;
        st.live_count += 1;
        let evicted = if st.pending.len() >= self.limits.max_pending_heads {
            st.pending.pop_front().map(|(_, evict_tx)| evict_tx)
        } else {
            None
        };
        st.pending.push_back((id, tx));
        (id, rx, evicted)
    }

    async fn leave_pending(&self, id: u64) {
        let mut st = self.state.lock().await;
        if let Some(pos) = st.pending.iter().position(|(pid, _)| *pid == id) {
            st.pending.remove(pos);
        }
    }

    async fn establish(
        &self,
        id: u64,
        capability: String,
        kind: ConnectionKind,
    ) -> Option<oneshot::Receiver<()>> {
        let (tx, rx) = oneshot::channel();
        let mut st = self.state.lock().await;
        if st.tunnels_count >= self.limits.max_tunnels {
            return None;
        }
        st.tunnels_count += 1;
        st.authenticated.insert(
            id,
            ConnectionControl {
                kind,
                capability,
                cancel_tx: Arc::new(Mutex::new(Some(tx))),
            },
        );
        Some(rx)
    }

    async fn register_redirected(&self) -> (u64, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let mut st = self.state.lock().await;
        st.next_id += 1;
        let id = st.next_id;
        st.live_count += 1;
        st.redirected.insert(id, tx);
        (id, rx)
    }

    async fn finish_connection(&self, id: u64) {
        let mut st = self.state.lock().await;
        if let Some(pos) = st.pending.iter().position(|(pid, _)| *pid == id) {
            st.pending.remove(pos);
        }
        if st.authenticated.remove(&id).is_some() {
            st.tunnels_count = st.tunnels_count.saturating_sub(1);
        }
        st.redirected.remove(&id);
        st.live_count = st.live_count.saturating_sub(1);
        if st.live_count == 0 {
            self.all_closed.notify_waiters();
        }
    }

    async fn open_tunnels(&self) -> usize {
        self.state.lock().await.tunnels_count
    }

    async fn is_retiring(&self) -> bool {
        self.state.lock().await.retiring
    }

    async fn take_dead_capabilities(
        &self,
        is_live: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> Vec<oneshot::Sender<()>> {
        let st = self.state.lock().await;
        let mut cancels = Vec::new();
        for ctrl in st.authenticated.values() {
            if !is_live(&ctrl.capability)
                && let Some(tx) = ctrl.cancel_tx.lock().await.take()
            {
                cancels.push(tx);
            }
        }
        cancels
    }

    async fn cancel_all_authenticated_and_redirected(&self) -> Vec<oneshot::Sender<()>> {
        let mut st = self.state.lock().await;
        let mut cancels = Vec::new();
        for ctrl in st.authenticated.values() {
            if let Some(tx) = ctrl.cancel_tx.lock().await.take() {
                cancels.push(tx);
            }
        }
        for (_, tx) in st.redirected.drain() {
            cancels.push(tx);
        }
        cancels
    }

    async fn retire_terminated(&self) -> Vec<oneshot::Sender<()>> {
        let mut st = self.state.lock().await;
        st.retiring = true;
        let mut cancels = Vec::new();
        for ctrl in st.authenticated.values() {
            if ctrl.kind == ConnectionKind::Terminated
                && let Some(tx) = ctrl.cancel_tx.lock().await.take()
            {
                cancels.push(tx);
            }
        }
        for (_, tx) in st.redirected.drain() {
            cancels.push(tx);
        }
        cancels
    }

    async fn cancel_all_connections(&self) -> Vec<oneshot::Sender<()>> {
        let mut cancels = self.cancel_all_authenticated_and_redirected().await;
        let mut st = self.state.lock().await;
        st.retiring = true;
        while let Some((_, tx)) = st.pending.pop_front() {
            cancels.push(tx);
        }
        cancels
    }

    async fn wait_all_closed(&self) {
        loop {
            let notified = self.all_closed.notified();
            if self.state.lock().await.live_count == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Handle to a running CONNECT / MITM / SNI server surface.
pub struct ConnectServerHandle {
    port: u16,
    transparent_port: Option<u16>,
    #[cfg(unix)]
    listening_fd: Mutex<Option<OwnedFd>>,
    accept_done: Arc<AtomicBool>,
    accept_stopped: Arc<Notify>,
    ledger: Arc<ConnectionLedger>,
    stop_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
    revalidator_handle: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for ConnectServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectServerHandle")
            .field("port", &self.port)
            .field("transparent_port", &self.transparent_port)
            .finish_non_exhaustive()
    }
}

impl ConnectServerHandle {
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    #[must_use]
    pub const fn transparent_port(&self) -> Option<u16> {
        self.transparent_port
    }

    /// Duplicates the bound CONNECT listening socket descriptor while the listener is active.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::NotConnected`] after `drain` or `close`, or any `dup` error.
    #[cfg(unix)]
    pub async fn clone_listening_fd(&self) -> std::io::Result<OwnedFd> {
        let guard = self.listening_fd.lock().await;
        let Some(ref fd) = *guard else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "CONNECT listening socket already closed",
            ));
        };
        fd.as_fd().try_clone_to_owned()
    }

    async fn stop_accepting(&self) {
        #[cfg(unix)]
        {
            *self.listening_fd.lock().await = None;
        }
        if let Some(tx) = self.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        let notified = self.accept_stopped.notified();
        if !self.accept_done.load(Ordering::SeqCst) {
            notified.await;
        }
    }

    pub async fn open_tunnels(&self) -> usize {
        self.ledger.open_tunnels().await
    }

    /// Stops accepting new connections immediately (releasing listening ports), terminates HTTP/MITM
    /// sessions while allowing blind tunnels to finish naturally, and resolves once all open
    /// connections have closed.
    pub async fn drain(&self) {
        self.stop_accepting().await;
        for tx in self.ledger.retire_terminated().await {
            let _ = tx.send(());
        }
        self.ledger.wait_all_closed().await;
        self.revalidator_handle.abort();
    }

    /// Stops accepting new connections and immediately closes every pending, terminated, and blind
    /// tunnel connection.
    pub async fn close(&self) {
        self.stop_accepting().await;
        for tx in self.ledger.cancel_all_connections().await {
            let _ = tx.send(());
        }
        self.ledger.wait_all_closed().await;
        self.revalidator_handle.abort();
    }
}

struct ServerState {
    config: ConnectServerConfig,
    ledger: Arc<ConnectionLedger>,
    generation: Mutex<String>,
}

impl ServerState {
    async fn check_generation(&self) {
        let Some(ref surface) = self.config.local_surface else {
            return;
        };
        let current = surface.mint_generation();
        let mut current_gen = self.generation.lock().await;
        if *current_gen == current {
            return;
        }
        if let Some(ref log) = self.config.log {
            log(
                "connect: the self-hosted mint changed, so every intercepted session and tunnel is ended and decided again on reconnection",
            );
        }
        *current_gen = current;
        drop(current_gen);
        for tx in self.ledger.cancel_all_authenticated_and_redirected().await {
            let _ = tx.send(());
        }
    }
}

async fn write_refusal(mut stream: TcpStream, status: &str, headers: &[(&str, &str)], body: &str) {
    let mut text = format!("HTTP/1.1 {status}\r\n");
    for (k, v) in headers {
        text.push_str(k);
        text.push_str(": ");
        text.push_str(v);
        text.push_str("\r\n");
    }
    text.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    ));
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

enum HeadReadResult {
    Complete { head: String, trailing: Bytes },
    TooLarge,
    Timeout,
    Evicted,
    Closed,
}

async fn read_connect_head(
    stream: &mut TcpStream,
    deadline: Duration,
    mut evict_rx: oneshot::Receiver<()>,
) -> HeadReadResult {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let timer = tokio::time::sleep(deadline);
    tokio::pin!(timer);

    loop {
        if let Some(pos) = buf
            .windows(HEAD_TERMINATOR.len())
            .position(|w| w == HEAD_TERMINATOR)
        {
            if pos > MAX_CONNECT_HEAD_BYTES {
                return HeadReadResult::TooLarge;
            }
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let trailing = Bytes::copy_from_slice(&buf[pos + HEAD_TERMINATOR.len()..]);
            return HeadReadResult::Complete { head, trailing };
        }
        if buf.len() > MAX_CONNECT_HEAD_BYTES {
            return HeadReadResult::TooLarge;
        }
        tokio::select! {
            () = &mut timer => return HeadReadResult::Timeout,
            _ = &mut evict_rx => return HeadReadResult::Evicted,
            read_res = stream.read(&mut chunk) => {
                match read_res {
                    Ok(0) | Err(_) => return HeadReadResult::Closed,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        }
    }
}

fn response_with_status_and_close(status: u16) -> Response<BoxBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_LENGTH, HeaderValue::from_static("0"))
        .header(CONNECTION, HeaderValue::from_static("close"))
        .body(empty_body())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

/// Relays an upgrade request to the session's real host. An accepted one becomes a byte channel both ways, and any other answer is passed on as the response it is, its body framed as the host framed it, so a refusal reaches the client while the host keeps its connection open.
async fn relay_http_upgrade(
    state: Arc<ServerState>,
    host: String,
    mut req: Request<BoxBody>,
    is_owned: bool,
) -> Response<BoxBody> {
    if let Some(ref capture) = state.config.capture {
        capture.upgrade(req.method().as_str(), &req.uri().to_string(), req.headers());
    }
    if is_owned {
        return response_with_status_and_close(404);
    }

    let from_client = hyper::upgrade::on(&mut req);
    let upstream_target = (state.config.upstream_for)(&host);
    let Ok(upstream) =
        dial_http_target_stream(&state.config.dialer, &upstream_target, Vec::new()).await
    else {
        return response_with_status_and_close(HTTP_BAD_GATEWAY);
    };
    let Ok((mut sender, connection)) = client_http1::handshake(TokioIo::new(upstream)).await else {
        return response_with_status_and_close(HTTP_BAD_GATEWAY);
    };
    tokio::spawn(connection.with_upgrades());

    if !req.headers().contains_key(HOST)
        && let Ok(value) = HeaderValue::from_str(&host)
    {
        req.headers_mut().insert(HOST, value);
    }
    let Ok(mut answered) = sender.send_request(req).await else {
        return response_with_status_and_close(HTTP_BAD_GATEWAY);
    };

    if answered.status() != StatusCode::SWITCHING_PROTOCOLS {
        let headers = forwardable_headers(answered.headers());
        let (mut parts, body) = answered.into_parts();
        parts.headers = headers;
        return Response::from_parts(
            parts,
            BoxBody::new(http_body_util::BodyExt::map_err(
                body,
                std::io::Error::other,
            )),
        );
    }

    let from_upstream = hyper::upgrade::on(&mut answered);
    let tap: Option<Arc<dyn StreamTap>> = state
        .config
        .capture
        .as_ref()
        .and_then(|c| c.tap_stream(&host));
    tokio::spawn(async move {
        if let (Ok(client), Ok(upstream)) = tokio::join!(from_client, from_upstream) {
            pump_bidirectional(
                TokioIo::new(client),
                TokioIo::new(upstream),
                Bytes::new(),
                tap,
            )
            .await;
        }
    });
    let (parts, _) = answered.into_parts();
    Response::from_parts(parts, empty_body())
}

async fn send_rewritten_request(
    state: &ServerState,
    forward_host: &str,
    decision: ForwardRewriteOutcome,
) -> Response<BoxBody> {
    match decision {
        ForwardRewriteOutcome::Answer(resp) => resp,
        ForwardRewriteOutcome::Rewrite {
            authorization,
            target,
            mut req,
        } => {
            if let Ok(val) = HeaderValue::from_str(&authorization) {
                req.headers_mut().insert(http::header::AUTHORIZATION, val);
            }
            if let Ok(uri) = target.parse() {
                *req.uri_mut() = uri;
            }
            let obs: Option<Arc<dyn PassthroughObserver>> =
                state.config.capture.as_ref().map(|c| {
                    let target_str = req.uri().to_string();
                    c.observe_passthrough(req.method().as_str(), &target_str, req.headers())
                });
            let upstream = (state.config.upstream_for)(forward_host);
            state
                .config
                .http_client
                .forward_streaming(&upstream, req, obs)
                .await
        }
        ForwardRewriteOutcome::Pass(req) => {
            let obs: Option<Arc<dyn PassthroughObserver>> =
                state.config.capture.as_ref().map(|c| {
                    let target_str = req.uri().to_string();
                    c.observe_passthrough(req.method().as_str(), &target_str, req.headers())
                });
            let upstream = (state.config.upstream_for)(forward_host);
            state
                .config
                .http_client
                .forward_streaming(&upstream, req, obs)
                .await
        }
    }
}

async fn handle_host_http_request(
    state: Arc<ServerState>,
    host: String,
    tunnel_token: Option<String>,
    is_owned: bool,
    mut req: Request<BoxBody>,
) -> Response<BoxBody> {
    state.check_generation().await;

    let raw_target = req
        .uri()
        .path_and_query()
        .map_or_else(|| req.uri().to_string(), ToString::to_string);
    let Some(canonical) = canonical_request_target(Some(&raw_target)) else {
        return response_with_status_and_close(400);
    };
    let Ok(parsed_uri) = canonical.parse::<http::Uri>() else {
        return response_with_status_and_close(400);
    };
    *req.uri_mut() = parsed_uri;

    if req.headers().contains_key(UPGRADE) {
        return relay_http_upgrade(state, host, req, is_owned).await;
    }

    if is_owned && let Some(ref surface) = state.config.local_surface {
        match surface.serve(&host, req).await {
            LocalSurfaceOutcome::Served(resp) => return resp,
            LocalSurfaceOutcome::Pass(returned_req) => req = returned_req,
        }
    }

    if host == state.config.routed_host && served_by_pipeline(Some(&canonical)) {
        if !is_owned && let Some(ref rewrite_fn) = state.config.rewrite_forwarded_authorization {
            match rewrite_fn(host.clone(), req, tunnel_token.clone()).await {
                ForwardRewriteOutcome::Pass(returned) => req = returned,
                other => return send_rewritten_request(&state, &host, other).await,
            }
        }
        if let Some(ref token) = tunnel_token
            && !token.is_empty()
            && let Ok(auth_name) = HeaderName::from_bytes(AUTH_HEADER.as_bytes())
            && !req.headers().contains_key(&auth_name)
            && let Ok(val) = HeaderValue::from_str(token)
        {
            req.headers_mut().insert(auth_name, val);
        }
        if let Ok(sh_name) = HeaderName::from_bytes(SELF_HOSTED_HEADER.as_bytes()) {
            if is_owned {
                req.headers_mut()
                    .insert(sh_name, HeaderValue::from_static("1"));
            } else {
                req.headers_mut().remove(&sh_name);
            }
        }
        return (state.config.serve_routed)(req).await;
    }

    if is_owned {
        return response_with_status_and_close(404);
    }

    if let Some(ref rewrite_fn) = state.config.rewrite_forwarded_authorization {
        let decision = rewrite_fn(host.clone(), req, tunnel_token).await;
        return send_rewritten_request(&state, &host, decision).await;
    }

    let obs = state.config.capture.as_ref().map(|c| {
        let target_str = req.uri().to_string();
        c.observe_passthrough(req.method().as_str(), &target_str, req.headers())
    });
    let upstream = (state.config.upstream_for)(&host);
    state
        .config
        .http_client
        .forward_streaming(&upstream, req, obs)
        .await
}

async fn serve_parsed_tls_session<S>(
    state: Arc<ServerState>,
    tls_stream: S,
    host: String,
    capability: Option<String>,
    is_owned: bool,
    mut cancel_rx: oneshot::Receiver<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let retiring_at_start = state.ledger.is_retiring().await;
    let served_one = Arc::new(AtomicBool::new(false));
    let conn_notify = Arc::new(Notify::new());

    // Keep hyper::ext::OnUpgrade alive on `req` by converting body in-place using `.map(...)`.
    let state_svc = Arc::clone(&state);
    let host_svc = host;
    let cap_svc = capability;
    let close_notify = Arc::clone(&conn_notify);
    let svc = service_fn(move |incoming: Request<Incoming>| {
        let state = Arc::clone(&state_svc);
        let host = host_svc.clone();
        let cap = cap_svc.clone();
        let served = Arc::clone(&served_one);
        let notify = Arc::clone(&close_notify);
        async move {
            let req = incoming.map(|body| {
                BoxBody::new(http_body_util::BodyExt::map_err(
                    body,
                    std::io::Error::other,
                ))
            });
            let mut resp = handle_host_http_request(state, host, cap, is_owned, req).await;
            if retiring_at_start && !served.swap(true, Ordering::SeqCst) {
                resp.headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                notify.notify_waiters();
            }
            Ok::<_, Infallible>(resp)
        }
    });

    let conn = server_http1::Builder::new()
        .serve_connection(TokioIo::new(tls_stream), svc)
        .with_upgrades();
    tokio::pin!(conn);

    if retiring_at_start {
        let late_timer = tokio::time::sleep(state.config.limits.head_deadline);
        tokio::select! {
            _ = &mut conn => {}
            () = late_timer => {}
            () = conn_notify.notified() => {
                conn.as_mut().graceful_shutdown();
                let _ = conn.await;
            }
            _ = &mut cancel_rx => {}
        }
    } else {
        tokio::select! {
            _ = &mut conn => {}
            _ = &mut cancel_rx => {
                conn.as_mut().graceful_shutdown();
                let _ = tokio::time::timeout(Duration::from_millis(50), conn).await;
            }
        }
    }
}

async fn serve_tap_tls_session<S>(
    state: Arc<ServerState>,
    tls_stream: tokio_rustls::server::TlsStream<S>,
    host: String,
    mut cancel_rx: oneshot::Receiver<()>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let client_alpn = tls_stream
        .get_ref()
        .1
        .alpn_protocol()
        .map(|proto| proto.to_vec());
    let alpn_offer: Vec<Vec<u8>> = client_alpn.into_iter().collect();
    let target = (state.config.upstream_for)(&host);
    let Ok(upstream) = dial_http_target_stream(&state.config.dialer, &target, alpn_offer).await
    else {
        return;
    };
    let tap = state
        .config
        .capture
        .as_ref()
        .and_then(|c| c.tap_stream(&host));
    tokio::select! {
        () = pump_bidirectional(tls_stream, upstream, Bytes::new(), tap) => {}
        _ = &mut cancel_rx => {}
    }
}

async fn handle_connect_connection(state: Arc<ServerState>, mut stream: TcpStream) {
    let (conn_id, rx, evicted) = state.ledger.register_pending().await;
    if let Some(evict_tx) = evicted {
        let _ = evict_tx.send(());
    }

    let outcome = read_connect_head(&mut stream, state.config.limits.head_deadline, rx).await;
    state.ledger.leave_pending(conn_id).await;

    let (head, trailing) = match outcome {
        HeadReadResult::Complete { head, trailing } => (head, trailing),
        HeadReadResult::TooLarge => {
            write_refusal(stream, "431 Request Header Fields Too Large", &[], "").await;
            state.ledger.finish_connection(conn_id).await;
            return;
        }
        HeadReadResult::Timeout | HeadReadResult::Evicted => {
            write_refusal(stream, "408 Request Timeout", &[], "").await;
            state.ledger.finish_connection(conn_id).await;
            return;
        }
        HeadReadResult::Closed => {
            state.ledger.finish_connection(conn_id).await;
            return;
        }
    };

    let (capability, target) = match parse_connect_head_text(&head, &|tok| {
        (state.config.is_live_capability)(tok) == Ok(true)
    }) {
        ConnectHeadDecision::Unauthorized => {
            let challenge = format!("Basic realm=\"{CONNECT_PROXY_REALM}\"");
            write_refusal(
                stream,
                "407 Proxy Authentication Required",
                &[("Proxy-Authenticate", &challenge)],
                "",
            )
            .await;
            state.ledger.finish_connection(conn_id).await;
            return;
        }
        ConnectHeadDecision::BadRequest { refusal } => {
            if let Some(ref reason) = refusal {
                write_refusal(stream, "400 Bad Request", &[(REFUSAL_HEADER, reason)], "").await;
            } else {
                write_refusal(stream, "400 Bad Request", &[], "").await;
            }
            state.ledger.finish_connection(conn_id).await;
            return;
        }
        ConnectHeadDecision::Authorized { capability, target } => (capability, target),
    };

    state.check_generation().await;
    let is_owned = state
        .config
        .local_surface
        .as_ref()
        .is_some_and(|s| s.owns_launch(&capability));
    let intercepted = is_intercepted_host(&target.host, &state.config.intercept_hosts)
        && !(is_owned && target.host == CONNECT_CONNECTOR_PROXY_HOST);

    if !intercepted && is_owned {
        if let Some(ref capture) = state.config.capture {
            capture.refused_tunnel(&target.host, target.port);
        }
        let reason = format!(
            "the front door's self-hosted Remote Control mode does not tunnel to {}: a self-hosted session reaches no host the door does not serve itself",
            target.host
        );
        write_refusal(
            stream,
            "403 Forbidden",
            &[
                (REFUSAL_HEADER, SELF_HOSTED_TUNNEL_REFUSAL),
                ("content-type", "text/plain; charset=utf-8"),
            ],
            &reason,
        )
        .await;
        state.ledger.finish_connection(conn_id).await;
        return;
    }

    let kind = if intercepted {
        ConnectionKind::Terminated
    } else {
        ConnectionKind::Blind
    };
    let Some(mut cancel_rx) = state
        .ledger
        .establish(conn_id, capability.clone(), kind)
        .await
    else {
        write_refusal(stream, "503 Service Unavailable", &[], "").await;
        state.ledger.finish_connection(conn_id).await;
        return;
    };

    if let Some(ref capture) = state.config.capture {
        capture.connect(&target.host, target.port, intercepted);
    }

    if stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
        || stream.flush().await.is_err()
    {
        state.ledger.finish_connection(conn_id).await;
        return;
    }

    if !intercepted {
        let dial_res = tokio::select! {
            res = state.config.dialer.dial_tcp_ephemeral(&target.host, target.port) => res,
            _ = &mut cancel_rx => {
                state.ledger.finish_connection(conn_id).await;
                return;
            }
        };
        let Ok(upstream) = dial_res else {
            state.ledger.finish_connection(conn_id).await;
            return;
        };
        let prefixed = PrefixedIo::new(trailing, stream);
        tokio::select! {
            () = pump_bidirectional(prefixed, upstream, Bytes::new(), None) => {}
            _ = &mut cancel_rx => {}
        }
        state.ledger.finish_connection(conn_id).await;
        return;
    }

    let Ok(leaf) = state.config.leaf_cache.get_or_mint(&target.host) else {
        state.ledger.finish_connection(conn_id).await;
        return;
    };
    let is_tap = !is_owned && state.config.tap_hosts.iter().any(|h| h == &target.host);
    let alpn: Vec<Vec<u8>> = if is_tap {
        TAP_ALPN_PROTOCOLS.iter().map(|s| (*s).to_vec()).collect()
    } else {
        Vec::new()
    };
    let Ok(acceptor) = tls_acceptor_for_leaf(&leaf, &alpn) else {
        state.ledger.finish_connection(conn_id).await;
        return;
    };
    let prefixed = PrefixedIo::new(trailing, stream);
    let tls_stream = match tokio::select! {
        res = acceptor.accept(prefixed) => res,
        _ = &mut cancel_rx => {
            state.ledger.finish_connection(conn_id).await;
            return;
        }
    } {
        Ok(s) => s,
        Err(_) => {
            state.ledger.finish_connection(conn_id).await;
            return;
        }
    };

    if is_tap {
        serve_tap_tls_session(Arc::clone(&state), tls_stream, target.host, cancel_rx).await;
    } else {
        serve_parsed_tls_session(
            Arc::clone(&state),
            tls_stream,
            target.host,
            Some(capability),
            is_owned,
            cancel_rx,
        )
        .await;
    }
    state.ledger.finish_connection(conn_id).await;
}

async fn handle_transparent_connection(
    state: Arc<ServerState>,
    stream: TcpStream,
    sni_acceptor: tokio_rustls::TlsAcceptor,
    transparent_cap: Option<String>,
) {
    let peer_port = stream.peer_addr().ok().map_or(0, |a| a.port());
    let (conn_id, mut cancel_rx) = state.ledger.register_redirected().await;

    let tls_stream = match tokio::select! {
        res = sni_acceptor.accept(stream) => res,
        _ = &mut cancel_rx => {
            state.ledger.finish_connection(conn_id).await;
            return;
        }
    } {
        Ok(s) => s,
        Err(_) => {
            state.ledger.finish_connection(conn_id).await;
            return;
        }
    };

    let Some(host) = tls_stream.get_ref().1.server_name().map(str::to_owned) else {
        state.ledger.finish_connection(conn_id).await;
        return;
    };
    let is_owned = match state.config.local_surface {
        Some(ref surface) => {
            state.check_generation().await;
            match surface.owns_peer(peer_port).await {
                Ok(v) => v,
                Err(err) => {
                    if let Some(ref log) = state.config.log {
                        log(&format!(
                            "connect: attributing a redirected {host} connection failed, so it is served as the local surface's: {err}"
                        ));
                    }
                    true
                }
            }
        }
        None => false,
    };

    if is_owned && host == CONNECT_CONNECTOR_PROXY_HOST {
        state.ledger.finish_connection(conn_id).await;
        return;
    }

    let is_tap = !is_owned && state.config.tap_hosts.iter().any(|h| h == &host);
    if is_tap {
        serve_tap_tls_session(Arc::clone(&state), tls_stream, host, cancel_rx).await;
    } else {
        serve_parsed_tls_session(
            Arc::clone(&state),
            tls_stream,
            host,
            transparent_cap,
            is_owned,
            cancel_rx,
        )
        .await;
    }
    state.ledger.finish_connection(conn_id).await;
}

/// Starts the multi-mode CONNECT / MITM / SNI proxy server and returns [`ConnectServerHandle`].
///
/// # Errors
///
/// Returns [`NetError`] if listener bind or SNI TLS configuration fails.
pub async fn start_connect_server(
    mut config: ConnectServerConfig,
    source: ListenSource,
) -> Result<ConnectServerHandle, NetError> {
    let listener: TcpListener = bind_loopback_sticky(source, 6, Duration::from_millis(50))
        .await
        .map_err(NetError::Io)?;
    let port = listener
        .local_addr()
        .map_err(NetError::Io)
        .map(|a: SocketAddr| a.port())?;

    #[cfg(unix)]
    let listening_fd = Mutex::new(Some(
        listener
            .as_fd()
            .try_clone_to_owned()
            .map_err(NetError::Io)?,
    ));
    let accept_done = Arc::new(AtomicBool::new(false));
    let accept_stopped = Arc::new(Notify::new());

    let transparent_listener = match config.transparent_source.take() {
        Some(src)
            if config
                .intercept_hosts
                .iter()
                .any(|h| h == &config.routed_host) =>
        {
            Some(bind_loopback_sticky(src, 6, Duration::from_millis(50)).await?)
        }
        _ => None,
    };
    let transparent_port = transparent_listener
        .as_ref()
        .and_then(|l| l.local_addr().ok().map(|a| a.port()));

    let mut sni_map = BTreeMap::new();
    for host in &config.intercept_hosts {
        let leaf = config.leaf_cache.get_or_mint(host)?;
        sni_map.insert(host.clone(), leaf);
    }
    let sni_acceptor = sni_tls_acceptor(sni_map)?;

    let initial_gen = config
        .local_surface
        .as_ref()
        .map_or_else(String::new, |s| s.mint_generation());
    let ledger = Arc::new(ConnectionLedger::new(config.limits));
    let state = Arc::new(ServerState {
        config,
        ledger: Arc::clone(&ledger),
        generation: Mutex::new(initial_gen),
    });

    let (stop_tx, mut stop_rx) = watch::channel(false);

    // Periodic capability & mint-generation revalidator.
    let state_reval = Arc::clone(&state);
    let interval_dur = state.config.limits.revalidate_interval;
    let revalidator_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval_dur);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            state_reval.check_generation().await;
            let dead = state_reval
                .ledger
                .take_dead_capabilities(&|tok| {
                    // A tunnel ends only when its launch is known to have.
                    (state_reval.config.is_live_capability)(tok) != Ok(false)
                })
                .await;
            for tx in dead {
                let _ = tx.send(());
            }
        }
    });

    // CONNECT accept loop (owns the TcpListener and drops it immediately when stop fires).
    let state_accept = Arc::clone(&state);
    let mut stop_rx_connect = stop_rx.clone();
    let accept_done_task = Arc::clone(&accept_done);
    let accept_stopped_task = Arc::clone(&accept_stopped);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                res = stop_rx_connect.changed() => {
                    let _ = res;
                    break;
                }
                (stream, _) = accepted(|| listener.accept()) => {
                    let st = Arc::clone(&state_accept);
                    tokio::spawn(async move {
                        handle_connect_connection(st, stream).await;
                    });
                }
            }
        }
        drop(listener);
        accept_done_task.store(true, Ordering::SeqCst);
        accept_stopped_task.notify_waiters();
    });

    if let Some(t_listener) = transparent_listener {
        let state_trans = Arc::clone(&state);
        let t_cap = state.config.transparent_capability.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        let _ = res;
                        break;
                    }
                    (stream, _) = accepted(|| t_listener.accept()) => {
                        let st = Arc::clone(&state_trans);
                        let acc = sni_acceptor.clone();
                        let cap = t_cap.clone();
                        tokio::spawn(async move {
                            handle_transparent_connection(st, stream, acc, cap).await;
                        });
                    }
                }
            }
        });
    }

    Ok(ConnectServerHandle {
        port,
        transparent_port,
        #[cfg(unix)]
        listening_fd,
        accept_done,
        accept_stopped,
        ledger,
        stop_tx: Arc::new(Mutex::new(Some(stop_tx))),
        revalidator_handle,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dial::{DoorDialer, SourcePortRange};
    use crate::dns::DoorLookup;
    use crate::http_client::full_body;
    use crate::tls::{TlsClientOptions, server_config_for_leaf, tls_connector};
    use crate::x509::{generate_ca, mint_leaf, now_unix_secs};
    use http::{HeaderMap, Method};
    use http_body_util::BodyExt;
    use std::net::Ipv4Addr;
    use tokio::sync::Mutex as TokioMutex;
    use tokio_rustls::TlsAcceptor;

    type TapChunkList = Arc<TokioMutex<Vec<(crate::tap::StreamDirection, Vec<u8>)>>>;

    struct RecordingTap {
        chunks: TapChunkList,
        ended: Arc<AtomicBool>,
    }

    impl StreamTap for RecordingTap {
        fn on_chunk(&self, direction: crate::tap::StreamDirection, chunk: &[u8]) {
            if let Ok(mut guard) = self.chunks.try_lock() {
                guard.push((direction, chunk.to_vec()));
            }
        }
        fn on_end(&self) {
            self.ended.store(true, Ordering::SeqCst);
        }
    }

    struct TestCapture {
        tap_chunks: TapChunkList,
        tap_ended: Arc<AtomicBool>,
        refused_tunnels: Arc<TokioMutex<Vec<(String, u16)>>>,
        upgrades: Arc<TokioMutex<Vec<String>>>,
    }

    impl ConnectCapture for TestCapture {
        fn tap_stream(&self, _host: &str) -> Option<Arc<dyn StreamTap>> {
            Some(Arc::new(RecordingTap {
                chunks: Arc::clone(&self.tap_chunks),
                ended: Arc::clone(&self.tap_ended),
            }))
        }
        fn connect(&self, _host: &str, _port: u16, _intercepted: bool) {}
        fn refused_tunnel(&self, host: &str, port: u16) {
            if let Ok(mut g) = self.refused_tunnels.try_lock() {
                g.push((host.to_owned(), port));
            }
        }
        fn observe_passthrough(
            &self,
            _method: &str,
            _target: &str,
            _headers: &HeaderMap,
        ) -> Arc<dyn PassthroughObserver> {
            struct NoopObs;
            impl PassthroughObserver for NoopObs {
                fn on_request_chunk(&self, _: &[u8]) {}
                fn on_request_end(&self) {}
                fn on_response(&self, _: u16, _: &HeaderMap) {}
                fn on_response_chunk(&self, _: &[u8]) {}
                fn on_end(&self) {}
            }
            Arc::new(NoopObs)
        }
        fn routed_forward(&self, _method: &str, _target: &str, _headers: &HeaderMap) {}
        fn upgrade(&self, _method: &str, target: &str, _headers: &HeaderMap) {
            if let Ok(mut g) = self.upgrades.try_lock() {
                g.push(target.to_owned());
            }
        }
    }

    struct StaticOwnedSurface;
    impl ConnectLocalSurface for StaticOwnedSurface {
        fn owns_launch(&self, capability: &str) -> bool {
            capability == "owned-cap"
        }
        fn owns_peer(
            &self,
            _peer_port: u16,
        ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>> {
            Box::pin(async { Ok(false) })
        }
        fn mint_generation(&self) -> String {
            "gen-1".to_owned()
        }
        fn serve(
            &self,
            _host: &str,
            req: Request<BoxBody>,
        ) -> Pin<Box<dyn Future<Output = LocalSurfaceOutcome> + Send + '_>> {
            Box::pin(async move {
                if req.uri().path() == "/local-only" {
                    LocalSurfaceOutcome::Served(Response::new(full_body("self-hosted")))
                } else {
                    LocalSurfaceOutcome::Pass(req)
                }
            })
        }
    }

    fn test_dialer() -> Arc<DoorDialer> {
        Arc::new(DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        ))
    }

    fn basic_auth(pass: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let input = format!("agent-shim:{pass}");
        let bytes = input.as_bytes();
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = chunk.get(1).copied().map_or(0, u32::from);
            let b2 = chunk.get(2).copied().map_or(0, u32::from);
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
            out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                ALPHABET[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                ALPHABET[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        format!("Basic {out}")
    }

    #[test]
    fn parse_connect_head_text_enforces_single_proxy_auth_and_authority() {
        let live = |t: &str| t == "good-cap";
        assert_eq!(
            parse_connect_head_text(
                "CONNECT api.anthropic.com HTTP/1.1\r\nhost: api.anthropic.com",
                &live
            ),
            ConnectHeadDecision::Unauthorized
        );
        let cred = basic_auth("good-cap");
        assert_eq!(
            parse_connect_head_text(
                &format!(
                    "CONNECT api.anthropic.com HTTP/1.1\r\nProxy-Authorization: {cred}\r\nProxy-Authorization: {cred}"
                ),
                &live
            ),
            ConnectHeadDecision::Unauthorized
        );
        assert_eq!(
            parse_connect_head_text(
                &format!("CONNECT 127.1 HTTP/1.1\r\nProxy-Authorization: {cred}"),
                &live
            ),
            ConnectHeadDecision::BadRequest {
                refusal: Some(
                    "a numeric host that is not a dotted-decimal IPv4 address".to_owned()
                ),
            }
        );
        assert_eq!(
            parse_connect_head_text(
                &format!("CONNECT API.Anthropic.COM. HTTP/1.1\r\nProxy-Authorization: {cred}"),
                &live
            ),
            ConnectHeadDecision::Authorized {
                capability: "good-cap".to_owned(),
                target: DialAuthority {
                    host: "api.anthropic.com".to_owned(),
                    port: 443,
                },
            }
        );
    }

    #[tokio::test]
    async fn connect_auth_limits_mitm_websocket_alpn_tap_blind_and_sni_flow() {
        let now = now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let leaf_cache = Arc::new(LeafCache::with_clock(ca.clone(), move || now));

        // Local TLS upstream stand-in for api.anthropic.com / platform.claude.com
        let up_api_leaf = mint_leaf(&ca, &["api.anthropic.com"], now).unwrap();
        let up_api_acc = TlsAcceptor::from(server_config_for_leaf(&up_api_leaf, &[]).unwrap());
        let up_api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_api_port = up_api_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = up_api_listener.accept().await else {
                    break;
                };
                let acc = up_api_acc.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(sock).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let n = tls.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if head.contains("get /refused") {
                        let _ = tls
                            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 6\r\nX-Reason: expired\r\n\r\ndenied")
                            .await;
                        // The host keeps its connection for another request.
                        let _ = tls.read(&mut buf).await;
                    } else if head.contains("upgrade: websocket") {
                        let _ = tls
                            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
                            .await;
                        let mut frame = [0u8; 5];
                        if tls.read_exact(&mut frame).await.is_ok() {
                            let _ = tls.write_all(&frame).await;
                        }
                    } else {
                        let body = b"upstream-non-routed";
                        let _ = tls
                            .write_all(
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                )
                                .as_bytes(),
                            )
                            .await;
                        let _ = tls.write_all(body).await;
                    }
                    let _ = tls.shutdown().await;
                });
            }
        });

        // Local tap upstream stand-in asserting exact ALPN offered (http/1.1)
        let up_tap_leaf = mint_leaf(&ca, &["platform.claude.com"], now).unwrap();
        let up_tap_acc = TlsAcceptor::from(
            server_config_for_leaf(&up_tap_leaf, &[b"h2".to_vec(), b"http/1.1".to_vec()]).unwrap(),
        );
        let up_tap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_tap_port = up_tap_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = up_tap_listener.accept().await else {
                    break;
                };
                let acc = up_tap_acc.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acc.accept(sock).await {
                        assert_eq!(
                            tls.get_ref().1.alpn_protocol(),
                            Some(b"http/1.1".as_slice())
                        );
                        let mut b = [0u8; 6];
                        if tls.read_exact(&mut b).await.is_ok() {
                            let _ = tls.write_all(b"TAPOK!").await;
                        }
                        let _ = tls.shutdown().await;
                    }
                });
            }
        });

        // Local echo server for blind tunnel test
        let blind_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let blind_port = blind_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = blind_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 16];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        let ca_cert_for_upstreams = ca.cert_pem.clone();
        let capture = Arc::new(TestCapture {
            tap_chunks: Arc::new(TokioMutex::new(Vec::new())),
            tap_ended: Arc::new(AtomicBool::new(false)),
            refused_tunnels: Arc::new(TokioMutex::new(Vec::new())),
            upgrades: Arc::new(TokioMutex::new(Vec::new())),
        });

        let dialer = test_dialer();
        let http_client = Arc::new(PooledHttpClient::new(Arc::clone(&dialer)));
        let server = start_connect_server(
            ConnectServerConfig {
                intercept_hosts: CONNECT_INTERCEPT_HOSTS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                routed_host: CONNECT_INTERCEPT_HOST.to_owned(),
                tap_hosts: CONNECT_TAP_HOSTS.iter().map(|s| (*s).to_owned()).collect(),
                leaf_cache,
                dialer,
                http_client,
                upstream_for: Arc::new(move |host| {
                    let port = if host == "platform.claude.com" {
                        up_tap_port
                    } else {
                        up_api_port
                    };
                    let mut t = HttpTarget::https("127.0.0.1", port);
                    t.servername = Some(host.to_owned());
                    t.ca_only = true;
                    t.extra_ca_pems = vec![ca_cert_for_upstreams.clone()];
                    t
                }),
                is_live_capability: Arc::new(|tok| Ok(tok == "live-cap" || tok == "owned-cap")),
                serve_routed: Arc::new(|req| {
                    Box::pin(async move {
                        let auth = req
                            .headers()
                            .get(AUTH_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        Response::new(full_body(format!("routed:{auth}")))
                    })
                }),
                rewrite_forwarded_authorization: None,
                local_surface: Some(Arc::new(StaticOwnedSurface)),
                capture: Some(capture.clone()),
                transparent_source: Some(ListenSource::PreferredPort(None)),
                transparent_capability: Some("transparent-cap".to_owned()),
                limits: ConnectLimits {
                    head_deadline: Duration::from_millis(200),
                    max_pending_heads: 2,
                    max_tunnels: 16,
                    revalidate_interval: Duration::from_millis(100),
                },
                log: None,
            },
            ListenSource::PreferredPort(None),
        )
        .await
        .unwrap();

        let proxy_addr: SocketAddr = format!("127.0.0.1:{}", server.port()).parse().unwrap();

        // 1. Missing Proxy-Authorization -> 407 with Basic realm
        let mut c407 = TcpStream::connect(proxy_addr).await.unwrap();
        c407.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut r407 = String::new();
        c407.read_to_string(&mut r407).await.unwrap();
        assert!(r407.starts_with("HTTP/1.1 407 Proxy Authentication Required"));
        assert!(r407.contains(CONNECT_PROXY_REALM));

        // 2. Oversized head -> 431
        let mut c431 = TcpStream::connect(proxy_addr).await.unwrap();
        let huge = format!(
            "CONNECT a.example:443 HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(8200)
        );
        c431.write_all(huge.as_bytes()).await.unwrap();
        let mut r431 = String::new();
        c431.read_to_string(&mut r431).await.unwrap();
        assert!(r431.starts_with("HTTP/1.1 431"));

        // 3. Slowloris head timeout -> 408
        let mut c408 = TcpStream::connect(proxy_addr).await.unwrap();
        c408.write_all(b"CONNECT example.com:443").await.unwrap();
        let mut r408 = String::new();
        c408.read_to_string(&mut r408).await.unwrap();
        assert!(r408.starts_with("HTTP/1.1 408 Request Timeout"));

        // 4. MITM routed /v1/messages + non-routed HTTPS passthrough over early-glued ClientHello!
        let live_cred = basic_auth("live-cap");
        let mut raw_mitm = TcpStream::connect(proxy_addr).await.unwrap();
        raw_mitm
            .write_all(
                format!(
                    "CONNECT api.anthropic.com:443 HTTP/1.1\r\nProxy-Authorization: {live_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut established = [0u8; 39];
        raw_mitm.read_exact(&mut established).await.unwrap();
        assert_eq!(&established, b"HTTP/1.1 200 Connection Established\r\n\r\n");

        let cli_tls = tls_connector(&TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![ca.cert_pem.clone()],
            ..Default::default()
        })
        .unwrap();
        let sni = rustls::pki_types::ServerName::try_from("api.anthropic.com".to_owned()).unwrap();
        let mitm_tls = cli_tls.connect(sni, raw_mitm).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(mitm_tls))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let routed_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header(HOST, "api.anthropic.com")
            .body(full_body("{}"))
            .unwrap();
        let routed_resp = sender.send_request(routed_req).await.unwrap();
        let routed_body = routed_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(routed_body.as_ref(), b"routed:live-cap");

        let pass_req = Request::builder()
            .method(Method::GET)
            .uri("/api/oauth/profile")
            .header(HOST, "api.anthropic.com")
            .body(empty_body())
            .unwrap();
        let pass_resp = sender.send_request(pass_req).await.unwrap();
        let pass_body = pass_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(pass_body.as_ref(), b"upstream-non-routed");

        // 5. Owned self-hosted CONNECT refuses blind tunnel with 403 + x-agent-shim-refusal
        let owned_cred = basic_auth("owned-cap");
        let mut c403 = TcpStream::connect(proxy_addr).await.unwrap();
        c403.write_all(
            format!(
                "CONNECT 127.0.0.1:{blind_port} HTTP/1.1\r\nProxy-Authorization: {owned_cred}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut r403 = String::new();
        c403.read_to_string(&mut r403).await.unwrap();
        assert!(r403.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(r403.contains(SELF_HOSTED_TUNNEL_REFUSAL));

        // 6. ALPN-mirrored byte tap on platform.claude.com
        let mut raw_tap = TcpStream::connect(proxy_addr).await.unwrap();
        raw_tap
            .write_all(
                format!(
                    "CONNECT platform.claude.com:443 HTTP/1.1\r\nProxy-Authorization: {live_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut est2 = [0u8; 39];
        raw_tap.read_exact(&mut est2).await.unwrap();
        let tap_tls_conn = tls_connector(&TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![ca.cert_pem.clone()],
            alpn_protocols: vec![b"http/1.1".to_vec()],
            ..Default::default()
        })
        .unwrap();
        let tap_sni =
            rustls::pki_types::ServerName::try_from("platform.claude.com".to_owned()).unwrap();
        let mut tap_tls = tap_tls_conn.connect(tap_sni, raw_tap).await.unwrap();
        tap_tls.write_all(b"HELLO!").await.unwrap();
        tap_tls.flush().await.unwrap();
        let mut tap_reply = [0u8; 6];
        tap_tls.read_exact(&mut tap_reply).await.unwrap();
        assert_eq!(&tap_reply, b"TAPOK!");
        drop(tap_tls);

        // 7. WebSocket 101 upgrade splicer through MITM
        let mut raw_ws = TcpStream::connect(proxy_addr).await.unwrap();
        raw_ws
            .write_all(
                format!(
                    "CONNECT api.anthropic.com:443 HTTP/1.1\r\nProxy-Authorization: {live_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        raw_ws.read_exact(&mut est2).await.unwrap();
        let ws_sni =
            rustls::pki_types::ServerName::try_from("api.anthropic.com".to_owned()).unwrap();
        let mut ws_tls = tls_connector(&TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![ca.cert_pem.clone()],
            ..Default::default()
        })
        .unwrap()
        .connect(ws_sni, raw_ws)
        .await
        .unwrap();
        ws_tls
            .write_all(b"GET /ws HTTP/1.1\r\nHost: api.anthropic.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        ws_tls.flush().await.unwrap();
        let mut ws_head = [0u8; 256];
        let mut total = 0usize;
        while !ws_head[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            let n = ws_tls.read(&mut ws_head[total..]).await.unwrap();
            assert!(n > 0);
            total += n;
        }
        assert!(String::from_utf8_lossy(&ws_head[..total]).starts_with("HTTP/1.1 101"));
        ws_tls.write_all(b"frame").await.unwrap();
        ws_tls.flush().await.unwrap();
        let mut echo = [0u8; 5];
        ws_tls.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"frame");
        drop(ws_tls);

        // 7b. A refused upgrade is the host's own answer, though the host keeps its connection open
        let mut raw_refused = TcpStream::connect(proxy_addr).await.unwrap();
        raw_refused
            .write_all(
                format!(
                    "CONNECT api.anthropic.com:443 HTTP/1.1\r\nProxy-Authorization: {live_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        raw_refused.read_exact(&mut est2).await.unwrap();
        let refused_sni =
            rustls::pki_types::ServerName::try_from("api.anthropic.com".to_owned()).unwrap();
        let mut refused_tls = tls_connector(&TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![ca.cert_pem.clone()],
            ..Default::default()
        })
        .unwrap()
        .connect(refused_sni, raw_refused)
        .await
        .unwrap();
        refused_tls
            .write_all(b"GET /refused HTTP/1.1\r\nHost: api.anthropic.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        refused_tls.flush().await.unwrap();
        let mut refusal = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut piece = [0u8; 256];
            while !refusal.ends_with(b"denied") {
                let n = refused_tls.read(&mut piece).await.unwrap();
                assert!(n > 0);
                refusal.extend_from_slice(&piece[..n]);
            }
        })
        .await
        .expect("a refused upgrade is answered at once");
        let refusal = String::from_utf8_lossy(&refusal).to_ascii_lowercase();
        assert!(refusal.starts_with("http/1.1 401") && refusal.contains("x-reason: expired"));
        drop(refused_tls);

        // 8. Transparent SNI listener rejects unknown SNI and accepts api.anthropic.com
        let t_port = server.transparent_port().unwrap();
        let t_addr: SocketAddr = format!("127.0.0.1:{t_port}").parse().unwrap();
        let raw_t_bad = TcpStream::connect(t_addr).await.unwrap();
        let bad_sni =
            rustls::pki_types::ServerName::try_from("unknown.example".to_owned()).unwrap();
        let bad_res = tls_connector(&TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![ca.cert_pem.clone()],
            danger_accept_invalid_certs: true,
            ..Default::default()
        })
        .unwrap()
        .connect(bad_sni, raw_t_bad)
        .await;
        assert!(bad_res.is_err());

        let raw_t_ok = TcpStream::connect(t_addr).await.unwrap();
        let ok_sni =
            rustls::pki_types::ServerName::try_from("api.anthropic.com".to_owned()).unwrap();
        let ok_t = cli_tls.connect(ok_sni, raw_t_ok).await.unwrap();
        let (mut t_send, t_conn) = hyper::client::conn::http1::handshake(TokioIo::new(ok_t))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = t_conn.await;
        });
        let t_resp = t_send
            .send_request(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/messages")
                    .header(HOST, "api.anthropic.com")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        let t_body = t_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(t_body.as_ref(), b"routed:transparent-cap");

        // 9. Blind tunnel echo works and closes cleanly
        let mut raw_blind = TcpStream::connect(proxy_addr).await.unwrap();
        raw_blind
            .write_all(
                format!(
                    "CONNECT 127.0.0.1:{blind_port} HTTP/1.1\r\nProxy-Authorization: {live_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        raw_blind.read_exact(&mut est2).await.unwrap();
        raw_blind.write_all(b"blind").await.unwrap();
        let mut blind_back = [0u8; 5];
        raw_blind.read_exact(&mut blind_back).await.unwrap();
        assert_eq!(&blind_back, b"blind");
        drop(raw_blind);

        // 10. Owned self-hosted MITM serves /local-only, forwards /v1/messages, refuses /other & WS with 404
        let mut raw_owned = TcpStream::connect(proxy_addr).await.unwrap();
        raw_owned
            .write_all(
                format!(
                    "CONNECT api.anthropic.com:443 HTTP/1.1\r\nProxy-Authorization: {owned_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        raw_owned.read_exact(&mut est2).await.unwrap();
        let owned_sni =
            rustls::pki_types::ServerName::try_from("api.anthropic.com".to_owned()).unwrap();
        let owned_tls = cli_tls.connect(owned_sni, raw_owned).await.unwrap();
        let (mut owned_send, owned_conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(owned_tls))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = owned_conn.await;
        });

        let local_resp = owned_send
            .send_request(
                Request::builder()
                    .method(Method::GET)
                    .uri("/local-only")
                    .header(HOST, "api.anthropic.com")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(local_resp.status(), StatusCode::OK);
        let local_body = local_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(local_body.as_ref(), b"self-hosted");

        let owned_routed_resp = owned_send
            .send_request(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/messages")
                    .header(HOST, "api.anthropic.com")
                    .body(full_body("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(owned_routed_resp.status(), StatusCode::OK);
        let owned_routed_body = owned_routed_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(owned_routed_body.as_ref(), b"routed:owned-cap");

        let owned_other_resp = owned_send
            .send_request(
                Request::builder()
                    .method(Method::GET)
                    .uri("/other")
                    .header(HOST, "api.anthropic.com")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(owned_other_resp.status(), StatusCode::NOT_FOUND);

        drop(owned_send);

        let mut raw_owned_ws = TcpStream::connect(proxy_addr).await.unwrap();
        raw_owned_ws
            .write_all(
                format!(
                    "CONNECT api.anthropic.com:443 HTTP/1.1\r\nProxy-Authorization: {owned_cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        raw_owned_ws.read_exact(&mut est2).await.unwrap();
        let owned_ws_sni =
            rustls::pki_types::ServerName::try_from("api.anthropic.com".to_owned()).unwrap();
        let owned_ws_tls = cli_tls.connect(owned_ws_sni, raw_owned_ws).await.unwrap();
        let (mut owned_ws_send, owned_ws_conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(owned_ws_tls))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = owned_ws_conn.await;
        });

        let owned_ws_resp = owned_ws_send
            .send_request(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ws")
                    .header(HOST, "api.anthropic.com")
                    .header(CONNECTION, "Upgrade")
                    .header(UPGRADE, "websocket")
                    .body(empty_body())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(owned_ws_resp.status(), StatusCode::NOT_FOUND);
        drop(owned_ws_send);

        // Verify capture callbacks observed refused tunnel, upgrades, and tap stream.
        assert!(
            capture
                .refused_tunnels
                .lock()
                .await
                .contains(&("127.0.0.1".to_owned(), blind_port))
        );
        assert!(capture.upgrades.lock().await.contains(&"/ws".to_owned()));
        assert!(!capture.tap_chunks.lock().await.is_empty());

        server.close().await;
    }

    #[tokio::test]
    async fn connect_evicts_oldest_pending_head_caps_tunnels_and_drains_gracefully() {
        let now = now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let leaf_cache = Arc::new(LeafCache::with_clock(ca.clone(), move || now));

        // Persistent echo server for blind tunnel liveness during drain.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = echo_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let server = Arc::new(
            start_connect_server(
                ConnectServerConfig {
                    intercept_hosts: vec![CONNECT_INTERCEPT_HOST.to_owned()],
                    routed_host: CONNECT_INTERCEPT_HOST.to_owned(),
                    tap_hosts: Vec::new(),
                    leaf_cache,
                    dialer: test_dialer(),
                    http_client: Arc::new(PooledHttpClient::new(test_dialer())),
                    upstream_for: Arc::new(|_| HttpTarget::https("127.0.0.1", 1)),
                    is_live_capability: Arc::new(|tok| Ok(tok == "cap")),
                    serve_routed: Arc::new(|_| Box::pin(async { Response::new(full_body("ok")) })),
                    rewrite_forwarded_authorization: None,
                    local_surface: None,
                    capture: None,
                    transparent_source: None,
                    transparent_capability: None,
                    limits: ConnectLimits {
                        head_deadline: Duration::from_secs(5),
                        max_pending_heads: 2,
                        max_tunnels: 1,
                        revalidate_interval: Duration::from_secs(5),
                    },
                    log: None,
                },
                ListenSource::PreferredPort(None),
            )
            .await
            .unwrap(),
        );
        let proxy_addr: SocketAddr = format!("127.0.0.1:{}", server.port()).parse().unwrap();

        // 1. max_pending_heads = 2 evicts the oldest incomplete head with 408 before deadline.
        let mut p1 = TcpStream::connect(proxy_addr).await.unwrap();
        p1.write_all(b"CONNECT a.example:443").await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;

        let mut p2 = TcpStream::connect(proxy_addr).await.unwrap();
        p2.write_all(b"CONNECT b.example:443").await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;

        let mut p3 = TcpStream::connect(proxy_addr).await.unwrap();
        p3.write_all(b"CONNECT c.example:443").await.unwrap();

        let mut evicted = String::new();
        tokio::time::timeout(Duration::from_secs(1), p1.read_to_string(&mut evicted))
            .await
            .expect("oldest pending head should be evicted immediately")
            .unwrap();
        assert!(evicted.starts_with("HTTP/1.1 408 Request Timeout"));
        drop(p2);
        drop(p3);

        // 2. max_tunnels = 1 allows one open tunnel and refuses a second with 503.
        let cred = basic_auth("cap");
        let mut t1 = TcpStream::connect(proxy_addr).await.unwrap();
        t1.write_all(
            format!(
                "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nProxy-Authorization: {cred}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut est = [0u8; 39];
        t1.read_exact(&mut est).await.unwrap();
        assert_eq!(&est, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        assert_eq!(server.open_tunnels().await, 1);

        let mut t2 = TcpStream::connect(proxy_addr).await.unwrap();
        t2.write_all(
            format!(
                "CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nProxy-Authorization: {cred}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut r503 = String::new();
        t2.read_to_string(&mut r503).await.unwrap();
        assert!(r503.starts_with("HTTP/1.1 503 Service Unavailable"));

        // 3. drain() stops accepting new connections and keeps the blind tunnel open until EOF.
        let server_drain = Arc::clone(&server);
        let drain_task = tokio::spawn(async move {
            server_drain.drain().await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !drain_task.is_finished(),
            "drain must wait for open blind tunnel"
        );

        t1.write_all(b"still-alive").await.unwrap();
        let mut echo = [0u8; 11];
        t1.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"still-alive");

        drop(t1);
        tokio::time::timeout(Duration::from_secs(2), drain_task)
            .await
            .expect("drain should resolve once blind tunnel closes")
            .unwrap();
    }
}
