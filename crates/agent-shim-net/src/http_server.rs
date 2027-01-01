//! General-purpose HTTP/1.1 & TLS listener with graceful drain, force close,
//! Unix listening-socket FD cloning for zero-downtime `SIGUSR2` handover, health check,
//! and RFC 4122 UUID v4 generation backed by `ring::rand::SystemRandom`.

use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::accept::accepted;
use crate::dial::{DoorDialer, SourcePortRange};
use crate::dns::DoorLookup;
use crate::error::NetError;
use crate::http_client::{
    BoxBody, HttpTarget, ListenSource, PooledHttpClient, bind_loopback_sticky, empty_body,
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

/// How long a client may take over its TLS handshake, and over the head of a request it has begun or is expected to send: the bounds Node's servers set.
const TLS_HANDSHAKE_DEADLINE: Duration = Duration::from_secs(120);
const REQUEST_HEAD_DEADLINE: Duration = Duration::from_secs(60);

/// What the server is doing with the connections it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Serving,
    /// Each connection is ended once it has answered what it is asked, which for one not yet asked anything is its first request.
    Draining,
    Closed,
}

/// The connections open, each counted for as long as its [`Open`] lives.
struct Connections {
    stage: watch::Sender<Stage>,
    open: watch::Sender<usize>,
}

/// A connection's place in the count, given up when it is dropped, however the task serving it ends.
struct Open(Arc<Connections>);

impl Connections {
    fn open(self: &Arc<Self>) -> Open {
        self.open.send_modify(|open| *open += 1);
        Open(Arc::clone(self))
    }

    /// Moves every connection to `stage` and returns once none is open.
    async fn end(&self, stage: Stage) {
        self.stage.send_replace(stage);
        let mut open = self.open.subscribe();
        // The sender is this value's own, so the wait ends only with the count.
        let _ = open.wait_for(|open| *open == 0).await;
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.send_modify(|open| *open -= 1);
    }
}

/// Resolves once the server is closed.
async fn closed(stage: &mut watch::Receiver<Stage>) {
    if stage
        .wait_for(|stage| *stage == Stage::Closed)
        .await
        .is_err()
    {
        std::future::pending::<()>().await;
    }
}

/// Handle to a running HTTP or HTTPS server created by [`start_http_server`].
pub struct HttpServerHandle {
    port: u16,
    #[cfg(unix)]
    listening_fd: Mutex<Option<OwnedFd>>,
    stop_tx: watch::Sender<bool>,
    accepting: Mutex<Option<JoinHandle<()>>>,
    connections: Arc<Connections>,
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
        self.stop_tx.send_replace(true);
        let mut accepting = self.accepting.lock().await;
        if let Some(listener) = accepting.take() {
            let _ = listener.await;
        }
    }

    /// Stops accepting new connections, releasing the listening socket at once, and returns when each connection has been answered what it asked and has ended. One accepted but not yet asked anything is given the time allowed for a request's head to ask.
    pub async fn drain(&self) {
        self.stop_accepting().await;
        self.connections.end(Stage::Draining).await;
    }

    /// Stops accepting new connections and ends every one it has at once.
    pub async fn close(&self) {
        self.stop_accepting().await;
        self.connections.end(Stage::Closed).await;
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
    let connections = Arc::new(Connections {
        stage: watch::Sender::new(Stage::Serving),
        open: watch::Sender::new(0),
    });
    let accepted_into = Arc::clone(&connections);
    let accepting = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                (stream, peer) = accepted(|| listener.accept()) => {
                    let open = accepted_into.open();
                    let stage = accepted_into.stage.subscribe();
                    let (tls, handler) = (tls_acceptor.clone(), Arc::clone(&handler));
                    tokio::spawn(async move {
                        serve_accepted(stream, tls, peer, handler, stage).await;
                        drop(open);
                    });
                }
            }
        }
    });

    Ok(HttpServerHandle {
        port,
        #[cfg(unix)]
        listening_fd,
        stop_tx,
        accepting: Mutex::new(Some(accepting)),
        connections,
    })
}

async fn serve_accepted(
    stream: TcpStream,
    tls: Option<TlsAcceptor>,
    peer: SocketAddr,
    handler: HttpServerHandler,
    mut stage: watch::Receiver<Stage>,
) {
    let Some(acceptor) = tls else {
        serve_http_connection(stream, peer, handler, stage).await;
        return;
    };
    let handshake = tokio::time::timeout(TLS_HANDSHAKE_DEADLINE, acceptor.accept(stream));
    let secured = tokio::select! {
        secured = handshake => secured,
        () = closed(&mut stage) => return,
    };
    if let Ok(Ok(stream)) = secured {
        serve_http_connection(stream, peer, handler, stage).await;
    }
}

/// Answers one request, with 500 when its handler panicked, so the requests beside it are served on, and tells the client of a server that is draining to send no more.
async fn answer(
    handler: HttpServerHandler,
    request: Request<BoxBody>,
    peer: SocketAddr,
    gone: watch::Receiver<bool>,
    stage: watch::Receiver<Stage>,
) -> Result<Response<BoxBody>, Infallible> {
    let mut handling = handler(request, peer, gone);
    let answered = poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| handling.as_mut().poll(cx))).unwrap_or_else(|_| {
            let mut failed = Response::new(empty_body());
            *failed.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            Poll::Ready(failed)
        })
    });
    let mut answered = answered.await;
    if *stage.borrow() != Stage::Serving {
        let headers = answered.headers_mut();
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
    }
    Ok(answered)
}

async fn serve_http_connection<S>(
    stream: S,
    peer: SocketAddr,
    handler: HttpServerHandler,
    mut stage: watch::Receiver<Stage>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    struct Gone(watch::Sender<bool>);
    impl Drop for Gone {
        fn drop(&mut self) {
            self.0.send_replace(true);
        }
    }
    let gone = Gone(watch::Sender::new(false));
    let leaving = gone.0.subscribe();
    let asked = Arc::new(Notify::new());
    let (asks, staged) = (Arc::clone(&asked), stage.clone());
    let service = service_fn(move |incoming: Request<Incoming>| {
        asks.notify_one();
        let request = incoming.map(|body| BoxBody::new(body.map_err(io::Error::other)));
        let handler = Arc::clone(&handler);
        answer(handler, request, peer, leaving.clone(), staged.clone())
    });
    let http = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(REQUEST_HEAD_DEADLINE)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(http);

    let (mut was_asked, mut ending) = (false, false);
    let mut watched = stage.clone();
    loop {
        // A connection not yet asked anything is not idle: its first request may be on its way.
        if *stage.borrow_and_update() == Stage::Draining && was_asked && !ending {
            ending = true;
            http.as_mut().graceful_shutdown();
        }
        tokio::select! {
            _ = &mut http => return,
            () = closed(&mut watched) => return,
            () = asked.notified(), if !was_asked => was_asked = true,
            Ok(()) = stage.changed(), if !ending => {}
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
    use std::sync::atomic::{AtomicBool, Ordering};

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
