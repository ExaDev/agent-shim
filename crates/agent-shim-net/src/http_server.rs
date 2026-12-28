//! General-purpose HTTP/1.1 & TLS listener with graceful drain, force close,
//! Unix listening-socket FD cloning for zero-downtime `SIGUSR2` handover, health check,
//! and RFC 4122 UUID v4 generation backed by `ring::rand::SystemRandom`.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::{Mutex, Notify, oneshot, watch};

use crate::dial::{DoorDialer, SourcePortRange};
use crate::dns::DoorLookup;
use crate::error::NetError;
use crate::http_client::{
    AsyncReadWrite, BoxBody, HttpTarget, ListenSource, PooledHttpClient, bind_loopback_sticky,
};
use crate::tls::tls_acceptor_for_leaf;
use crate::x509::LeafCert;

/// Request handler invoked by [`start_http_server`] for every incoming HTTP/1.1 request.
///
/// The `watch::Receiver<bool>` transitions to `true` if the underlying client connection
/// closes/disconnects before the handler finishes responding.
pub type HttpServerHandler = Arc<
    dyn Fn(
            Request<BoxBody>,
            SocketAddr,
            watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = Response<BoxBody>> + Send>>
        + Send
        + Sync,
>;

/// Generates an RFC 4122 version-4 UUID backed by `ring::rand::SystemRandom`.
#[must_use]
pub fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

#[derive(Clone, Copy)]
enum ShutdownSignal {
    Graceful,
    Force,
}

struct ActiveConnEntry {
    graceful: Option<oneshot::Sender<()>>,
    force: Option<oneshot::Sender<()>>,
}

struct ConnRegistry {
    next_id: u64,
    conns: std::collections::HashMap<u64, ActiveConnEntry>,
}

struct ConnTracker {
    registry: Mutex<ConnRegistry>,
    all_closed: Notify,
}

impl ConnTracker {
    fn new() -> Self {
        Self {
            registry: Mutex::new(ConnRegistry {
                next_id: 0,
                conns: std::collections::HashMap::new(),
            }),
            all_closed: Notify::new(),
        }
    }

    async fn register(&self) -> (u64, oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (grace_tx, grace_rx) = oneshot::channel();
        let (force_tx, force_rx) = oneshot::channel();
        let mut guard = self.registry.lock().await;
        guard.next_id = guard.next_id.wrapping_add(1);
        let id = guard.next_id;
        guard.conns.insert(
            id,
            ActiveConnEntry {
                graceful: Some(grace_tx),
                force: Some(force_tx),
            },
        );
        (id, grace_rx, force_rx)
    }

    async fn unregister(&self, id: u64) {
        let empty = {
            let mut guard = self.registry.lock().await;
            guard.conns.remove(&id);
            guard.conns.is_empty()
        };
        if empty {
            self.all_closed.notify_waiters();
        }
    }

    async fn signal_all(&self, mode: ShutdownSignal) {
        match mode {
            ShutdownSignal::Graceful => {
                let txs: Vec<oneshot::Sender<()>> = {
                    let mut guard = self.registry.lock().await;
                    guard
                        .conns
                        .values_mut()
                        .filter_map(|entry| entry.graceful.take())
                        .collect()
                };
                for tx in txs {
                    let _ = tx.send(());
                }
            }
            ShutdownSignal::Force => {
                let drained: Vec<(u64, ActiveConnEntry)> = {
                    let mut guard = self.registry.lock().await;
                    guard.conns.drain().collect()
                };
                for (_id, mut entry) in drained {
                    if let Some(tx) = entry.force.take() {
                        let _ = tx.send(());
                    }
                }
            }
        }
    }
}

struct LiveConns {
    tracker: ConnTracker,
    live_count: Mutex<usize>,
    zero_notify: Notify,
}

impl LiveConns {
    fn new() -> Self {
        Self {
            tracker: ConnTracker::new(),
            live_count: Mutex::new(0),
            zero_notify: Notify::new(),
        }
    }

    async fn enter(&self) -> (u64, oneshot::Receiver<()>, oneshot::Receiver<()>) {
        *self.live_count.lock().await += 1;
        self.tracker.register().await
    }

    async fn leave(&self, id: u64) {
        self.tracker.unregister(id).await;
        let zero = {
            let mut guard = self.live_count.lock().await;
            *guard = guard.saturating_sub(1);
            *guard == 0
        };
        if zero {
            self.zero_notify.notify_waiters();
        }
    }

    async fn wait_zero(&self) {
        loop {
            let notified = self.zero_notify.notified();
            if *self.live_count.lock().await == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Handle to a running HTTP or HTTPS server created by [`start_http_server`].
pub struct HttpServerHandle {
    port: u16,
    #[cfg(unix)]
    listening_fd: Mutex<Option<OwnedFd>>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    accept_done: Arc<AtomicBool>,
    accept_stopped: Arc<Notify>,
    conns: Arc<LiveConns>,
}

impl std::fmt::Debug for HttpServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpServerHandle")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl HttpServerHandle {
    /// Port on `127.0.0.1` this server bound or inherited.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Duplicates the bound loopback listening socket descriptor while the listener is active.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::NotConnected`] after `drain` or `close` has stopped accepting,
    /// or any `dup` OS error.
    #[cfg(unix)]
    pub async fn clone_listening_fd(&self) -> io::Result<OwnedFd> {
        let guard = self.listening_fd.lock().await;
        let Some(ref fd) = *guard else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "listening socket already closed",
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

    /// Stops accepting new connections immediately (releasing the listening socket) and gracefully
    /// drains active HTTP/1.1 keep-alive connections until all in-flight responses complete.
    pub async fn drain(&self) {
        self.stop_accepting().await;
        self.conns
            .tracker
            .signal_all(ShutdownSignal::Graceful)
            .await;
        self.conns.wait_zero().await;
    }

    /// Stops accepting new connections and immediately cancels all active HTTP/1.1 connections.
    pub async fn close(&self) {
        self.stop_accepting().await;
        self.conns.tracker.signal_all(ShutdownSignal::Force).await;
        self.conns.wait_zero().await;
    }
}

/// Starts a loopback HTTP/1.1 (or HTTPS when `tls` is `Some`) server on `127.0.0.1`.
///
/// # Errors
///
/// Returns [`NetError`] if socket binding or TLS acceptor construction fails.
pub async fn start_http_server(
    source: ListenSource,
    tls: Option<&LeafCert>,
    handler: HttpServerHandler,
) -> Result<HttpServerHandle, NetError> {
    let tls_acceptor = tls
        .map(|leaf| tls_acceptor_for_leaf(leaf, &[]))
        .transpose()?;
    let listener = bind_loopback_sticky(source, 6, Duration::from_millis(50)).await?;
    let port = listener.local_addr().map_err(NetError::Io)?.port();

    #[cfg(unix)]
    let listening_fd = Mutex::new(Some(
        listener
            .as_fd()
            .try_clone_to_owned()
            .map_err(NetError::Io)?,
    ));

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let accept_done = Arc::new(AtomicBool::new(false));
    let accept_stopped = Arc::new(Notify::new());
    let conns = Arc::new(LiveConns::new());

    let accept_done_task = Arc::clone(&accept_done);
    let accept_stopped_task = Arc::clone(&accept_stopped);
    let conns_task = Arc::clone(&conns);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    let _ = res;
                    break;
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer_addr)) => {
                            let acc = tls_acceptor.clone();
                            let h = Arc::clone(&handler);
                            let conns_conn = Arc::clone(&conns_task);
                            tokio::spawn(async move {
                                let (conn_id, grace_rx, force_rx) = conns_conn.enter().await;
                                let io: Pin<Box<dyn AsyncReadWrite + Send>> = match acc {
                                    Some(acceptor) => match acceptor.accept(stream).await {
                                        Ok(tls_stream) => Box::pin(tls_stream),
                                        Err(_) => {
                                            conns_conn.leave(conn_id).await;
                                            return;
                                        }
                                    },
                                    None => Box::pin(stream),
                                };
                                serve_http_connection(io, peer_addr, h, grace_rx, force_rx).await;
                                conns_conn.leave(conn_id).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        drop(listener);
        accept_done_task.store(true, Ordering::SeqCst);
        accept_stopped_task.notify_waiters();
    });

    Ok(HttpServerHandle {
        port,
        #[cfg(unix)]
        listening_fd,
        stop_tx: Mutex::new(Some(stop_tx)),
        accept_done,
        accept_stopped,
        conns,
    })
}

async fn serve_http_connection(
    io: Pin<Box<dyn AsyncReadWrite + Send>>,
    peer_addr: SocketAddr,
    handler: HttpServerHandler,
    mut grace_rx: oneshot::Receiver<()>,
    mut force_rx: oneshot::Receiver<()>,
) {
    let (disc_tx, disc_rx) = watch::channel(false);
    struct DisconnectGuard(watch::Sender<bool>);
    impl Drop for DisconnectGuard {
        fn drop(&mut self) {
            let _ = self.0.send(true);
        }
    }
    let _guard = DisconnectGuard(disc_tx);

    let svc = service_fn(move |incoming: Request<Incoming>| {
        let handler = Arc::clone(&handler);
        let disc = disc_rx.clone();
        async move {
            let req = incoming.map(|body| BoxBody::new(body.map_err(io::Error::other)));
            let resp = handler(req, peer_addr, disc).await;
            Ok::<_, Infallible>(resp)
        }
    });

    let conn = server_http1::Builder::new().serve_connection(TokioIo::new(io), svc);
    tokio::pin!(conn);

    tokio::select! {
        _ = &mut conn => {}
        Ok(()) = &mut force_rx => {}
        Ok(()) = &mut grace_rx => {
            conn.as_mut().graceful_shutdown();
            tokio::select! {
                _ = &mut conn => {}
                Ok(()) = &mut force_rx => {}
            }
        }
    }
}

/// Checks whether a frontdoor listener answers `GET /healthz` with HTTP 200 within `timeout`.
/// When `ca_pem` is `Some`, connects over TLS pinning strictly to that CA for `127.0.0.1`;
/// when `None`, connects over plain HTTP.
pub async fn check_health_once(port: u16, ca_pem: Option<&str>, timeout: Duration) -> bool {
    let lookup = Arc::new(DoorLookup::with_custom_resolver(|_| async {
        Ok(Vec::new())
    }));
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    let client = PooledHttpClient::new(dialer);
    let mut target = if ca_pem.is_some() {
        HttpTarget::https("127.0.0.1", port)
    } else {
        HttpTarget::http("127.0.0.1", port)
    };
    if let Some(pem) = ca_pem {
        target.ca_only = true;
        target.extra_ca_pems = vec![pem.to_owned()];
    }

    matches!(
        tokio::time::timeout(
            timeout,
            client.send_bytes(&target, Method::GET, "/healthz", HeaderMap::new(), Bytes::new()),
        )
        .await,
        Ok(Ok((status, _, _))) if status == StatusCode::OK
    )
}

/// Compares two arbitrary-length secret strings in constant time by hashing both with SHA-256
/// first so string length differences never leak through comparison timing.
#[must_use]
pub fn constant_time_sha256_eq(a: &str, b: &str) -> bool {
    let da = ring::digest::digest(&ring::digest::SHA256, a.as_bytes());
    let db = ring::digest::digest(&ring::digest::SHA256, b.as_bytes());
    let mut diff = 0u8;
    for (&x, &y) in da.as_ref().iter().zip(db.as_ref().iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::full_body;
    use crate::x509::{generate_ca, mint_leaf, now_unix_secs};

    fn health_handler(delay: Duration) -> HttpServerHandler {
        Arc::new(move |req, _addr, _disc| {
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if req.uri().path() == "/healthz" {
                    Response::new(full_body("ok"))
                } else {
                    Response::builder()
                        .status(404)
                        .body(full_body("not found"))
                        .unwrap()
                }
            })
        })
    }

    #[test]
    fn random_uuid_v4_has_canonical_rfc4122_format() {
        let a = random_uuid_v4();
        let b = random_uuid_v4();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert!(matches!(a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert!(constant_time_sha256_eq(&a, &a));
        assert!(!constant_time_sha256_eq(&a, &b));
        assert!(!constant_time_sha256_eq("short", "much-longer-token"));
        assert!(constant_time_sha256_eq("", ""));
    }

    #[tokio::test]
    async fn http_and_https_servers_answer_healthz_and_drain_cleanly() {
        let now = now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let leaf = mint_leaf(&ca, &["127.0.0.1", "localhost"], now).unwrap();
        let tls = start_http_server(
            ListenSource::PreferredPort(None),
            Some(&leaf),
            health_handler(Duration::ZERO),
        )
        .await
        .unwrap();
        assert!(check_health_once(tls.port(), Some(&ca.cert_pem), Duration::from_secs(2)).await);
        assert!(!check_health_once(tls.port(), None, Duration::from_millis(500)).await);
        tls.close().await;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let entered_h = Arc::clone(&entered);
        let release_h = Arc::clone(&release);
        let gate = Arc::new(AtomicBool::new(false));
        let gate_h = Arc::clone(&gate);
        let plain = Arc::new(
            start_http_server(
                ListenSource::PreferredPort(None),
                None,
                Arc::new(move |req, _addr, _disc| {
                    let entered_req = Arc::clone(&entered_h);
                    let release_req = Arc::clone(&release_h);
                    let wait_on_gate = gate_h.load(Ordering::SeqCst);
                    Box::pin(async move {
                        if wait_on_gate {
                            entered_req.notify_one();
                            release_req.notified().await;
                        }
                        if req.uri().path() == "/healthz" {
                            Response::new(full_body("ok"))
                        } else {
                            Response::builder()
                                .status(404)
                                .body(full_body("not found"))
                                .unwrap()
                        }
                    })
                }),
            )
            .await
            .unwrap(),
        );
        let p = plain.port();
        assert!(check_health_once(p, None, Duration::from_secs(2)).await);

        // In-flight request finishes during drain while new requests fail immediately once port closes.
        gate.store(true, Ordering::SeqCst);
        let inflight = tokio::spawn(check_health_once(p, None, Duration::from_secs(2)));
        entered.notified().await;

        let plain_drain = Arc::clone(&plain);
        let drain_task = tokio::spawn(async move {
            plain_drain.drain().await;
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!drain_task.is_finished());
        assert!(!check_health_once(p, None, Duration::from_millis(200)).await);

        release.notify_one();
        assert!(inflight.await.unwrap());
        tokio::time::timeout(Duration::from_secs(2), drain_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cloning_listening_fd_transfers_listener_seamlessly() {
        let old = start_http_server(
            ListenSource::PreferredPort(None),
            None,
            health_handler(Duration::ZERO),
        )
        .await
        .unwrap();
        let port = old.port();
        let fd = old.clone_listening_fd().await.unwrap();
        let std_listener = std::net::TcpListener::from(fd);

        let successor = start_http_server(
            ListenSource::Inherit(std_listener),
            None,
            health_handler(Duration::ZERO),
        )
        .await
        .unwrap();
        assert_eq!(successor.port(), port);

        old.drain().await;
        assert!(old.clone_listening_fd().await.is_err());
        assert!(check_health_once(port, None, Duration::from_secs(2)).await);
        successor.close().await;
    }
}
