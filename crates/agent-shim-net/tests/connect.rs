//! What ends a session or tunnel of the CONNECT surface, and what does not, over real sockets and real TLS.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_net::connect::{
    AUTH_HEADER, CONNECT_INTERCEPT_HOST, ConnectLimits, ConnectLocalSurface, ConnectServerConfig,
    ConnectServerHandle, ForwardRewriteOutcome, LocalSurfaceOutcome, SELF_HOSTED_HEADER,
    start_connect_server,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{BoxBody, HttpTarget, ListenSource, PooledHttpClient, full_body};
use agent_shim_net::tls::{TlsClientOptions, server_config_for_leaf, tls_connector};
use agent_shim_net::x509::{CaMaterial, LeafCache, generate_ca, mint_leaf, now_unix_secs};
use http::{Request, Response};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// `agent-shim:cap` and `agent-shim:other`, as a proxy credential carries them.
const CAP: &str = "Basic YWdlbnQtc2hpbTpjYXA=";
const OTHER: &str = "Basic YWdlbnQtc2hpbTpvdGhlcg==";
const HEAD_DEADLINE: Duration = Duration::from_millis(400);
/// Longer than the head deadline, as a model's first byte is.
const SLOW_ANSWER: Duration = Duration::from_millis(900);
const SOON: Duration = Duration::from_secs(5);

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// The door's own Remote Control surface: what it owns and the mint it decided that under.
#[derive(Default)]
struct Surface {
    mint: Mutex<String>,
    owns: AtomicBool,
}

impl Surface {
    fn mint_again(&self, mint: &str, owns: bool) {
        self.owns.store(owns, Ordering::SeqCst);
        mint.clone_into(&mut self.mint.lock().unwrap());
    }
}

impl ConnectLocalSurface for Surface {
    fn owns_launch(&self, _: &str) -> bool {
        self.owns.load(Ordering::SeqCst)
    }
    fn owns_peer(&self, _: u16) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>> {
        Box::pin(async { Ok(self.owns.load(Ordering::SeqCst)) })
    }
    fn mint_generation(&self) -> String {
        self.mint.lock().unwrap().clone()
    }
    fn serve(
        &self,
        _: &str,
        req: Request<BoxBody>,
    ) -> Pin<Box<dyn Future<Output = LocalSurfaceOutcome> + Send + '_>> {
        Box::pin(async move {
            match req.uri().path() {
                "/fails" => panic!("the surface failed while serving"),
                "/v1/messages" => LocalSurfaceOutcome::Pass(req),
                _ => LocalSurfaceOutcome::Served(Response::new(full_body("self-hosted"))),
            }
        })
    }
}

struct World {
    server: Arc<ConnectServerHandle>,
    surface: Arc<Surface>,
    ca: CaMaterial,
    live: Arc<Mutex<Vec<String>>>,
    /// Requests the real host was sent.
    forwarded: Arc<AtomicUsize>,
    echo_port: u16,
}

/// Serves one request per connection: a websocket that echoes, or a plain answer.
async fn real_host(ca: &CaMaterial, forwarded: Arc<AtomicUsize>) -> u16 {
    let leaf = mint_leaf(ca, &[CONNECT_INTERCEPT_HOST], now_unix_secs()).unwrap();
    let acceptor = TlsAcceptor::from(server_config_for_leaf(&leaf, &[]).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let forwarded = Arc::clone(&forwarded);
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(socket).await else {
                    return;
                };
                let Some(head) = read_head(&mut tls).await else {
                    return;
                };
                forwarded.fetch_add(1, Ordering::SeqCst);
                let head = head.to_ascii_lowercase();
                if head.contains("connection: upgrade") {
                    let _ = tls
                        .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
                        .await;
                    echo(tls).await;
                } else {
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nreal host")
                        .await;
                    let _ = tls.shutdown().await;
                }
            });
        }
    });
    port
}

async fn echo(mut stream: impl Stream) {
    let mut piece = [0u8; 64];
    while let Ok(n) = stream.read(&mut piece).await {
        if n == 0 || stream.write_all(&piece[..n]).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
    }
}

async fn read_head(stream: &mut impl Stream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    Some(String::from_utf8(head).unwrap())
}

fn dialer() -> Arc<DoorDialer> {
    Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(DoorLookup::with_custom_resolver(|_| async {
            Ok(vec![Ipv4Addr::LOCALHOST])
        })),
    ))
}

impl World {
    async fn start() -> Self {
        let ca = generate_ca(now_unix_secs()).unwrap();
        let forwarded = Arc::new(AtomicUsize::new(0));
        let host_port = real_host(&ca, Arc::clone(&forwarded)).await;
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = echo_listener.accept().await {
                tokio::spawn(echo(socket));
            }
        });
        let live = Arc::new(Mutex::new(vec!["cap".to_owned(), "other".to_owned()]));
        let surface = Arc::new(Surface::default());
        let (live_check, trusted) = (Arc::clone(&live), ca.cert_pem.clone());
        let config = ConnectServerConfig {
            intercept_hosts: vec![CONNECT_INTERCEPT_HOST.to_owned()],
            routed_host: CONNECT_INTERCEPT_HOST.to_owned(),
            tap_hosts: Vec::new(),
            leaf_cache: Arc::new(LeafCache::with_clock(ca.clone(), now_unix_secs)),
            dialer: dialer(),
            http_client: Arc::new(PooledHttpClient::new(dialer())),
            upstream_for: Arc::new(move |host| {
                let mut target = HttpTarget::https("127.0.0.1", host_port);
                target.servername = Some(host.to_owned());
                target.ca_only = true;
                target.extra_ca_pems = vec![trusted.clone()];
                target
            }),
            is_live_capability: Arc::new(move |token| {
                Ok(live_check.lock().unwrap().iter().any(|live| live == token))
            }),
            serve_routed: Arc::new(|req| {
                Box::pin(async move {
                    if req.uri().path() == "/v1/slow" {
                        tokio::time::sleep(SLOW_ANSWER).await;
                    }
                    let header = |name: &str| {
                        let value = req.headers().get(name);
                        value.map_or("none", |v| v.to_str().unwrap()).to_owned()
                    };
                    let (token, stamp) = (header(AUTH_HEADER), header(SELF_HOSTED_HEADER));
                    Response::new(full_body(format!("token={token} owned={stamp}")))
                })
            }),
            rewrite_forwarded_authorization: Some(Arc::new(|_, req, _| {
                Box::pin(async move {
                    if req.uri().path().ends_with("/unread") {
                        return ForwardRewriteOutcome::Failed("no listing".to_owned());
                    }
                    ForwardRewriteOutcome::Pass(req)
                })
            })),
            local_surface: Some(Arc::clone(&surface) as Arc<dyn ConnectLocalSurface>),
            capture: None,
            transparent_source: Some(ListenSource::PreferredPort(None)),
            transparent_capability: Some("transparent".to_owned()),
            limits: ConnectLimits {
                head_deadline: HEAD_DEADLINE,
                max_pending_heads: 16,
                max_tunnels: 16,
                revalidate_interval: Duration::from_millis(50),
            },
            log: None,
        };
        let server = start_connect_server(config, ListenSource::PreferredPort(None))
            .await
            .unwrap();
        Self {
            server: Arc::new(server),
            surface,
            ca,
            live,
            forwarded,
            echo_port,
        }
    }

    async fn dial(&self) -> TcpStream {
        dial(self.server.port()).await
    }

    /// Opens a CONNECT to `authority` and returns the stream with the status line answered.
    async fn connect(&self, authority: &str, credential: &str) -> (TcpStream, String) {
        let mut stream = self.dial().await;
        send_connect(&mut stream, authority, credential).await;
        let head = read_head(&mut stream).await.unwrap();
        (stream, head.lines().next().unwrap().to_owned())
    }

    async fn tunnel(&self, credential: &str) -> TcpStream {
        let authority = format!("127.0.0.1:{}", self.echo_port);
        let (stream, status) = self.connect(&authority, credential).await;
        assert!(status.contains(" 200 "), "{status}");
        stream
    }

    async fn secure(&self, stream: TcpStream) -> std::io::Result<impl Stream + use<>> {
        let connector = tls_connector(&TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![self.ca.cert_pem.clone()],
            ..TlsClientOptions::default()
        })
        .unwrap();
        let name = CONNECT_INTERCEPT_HOST.to_owned().try_into().unwrap();
        connector.connect(name, stream).await
    }

    /// A terminated session with the API host.
    async fn session(&self, credential: &str) -> impl Stream + use<> {
        let authority = format!("{CONNECT_INTERCEPT_HOST}:443");
        let (stream, status) = self.connect(&authority, credential).await;
        assert!(status.contains(" 200 "), "{status}");
        self.secure(stream).await.unwrap()
    }

    fn end_launch(&self, capability: &str) {
        self.live.lock().unwrap().retain(|live| live != capability);
    }

    fn drain(&self) -> tokio::task::JoinHandle<()> {
        let server = Arc::clone(&self.server);
        tokio::spawn(async move { server.drain().await })
    }
}

async fn dial(port: u16) -> TcpStream {
    TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .unwrap()
}

async fn send_connect(stream: &mut TcpStream, authority: &str, credential: &str) {
    let head = format!("CONNECT {authority} HTTP/1.1\r\nProxy-Authorization: {credential}\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
}

/// Sends a GET with `headers` and returns the head and body answered, or `None` when the session ended without an answer.
async fn get(stream: &mut impl Stream, path: &str, headers: &str) -> Option<(String, String)> {
    let request = format!("GET {path} HTTP/1.1\r\nHost: {CONNECT_INTERCEPT_HOST}\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    stream.flush().await.ok()?;
    let head = soon(read_head(stream)).await?;
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await.ok()?;
    Some((head, String::from_utf8(body).unwrap()))
}

async fn body_of(stream: &mut impl Stream, path: &str) -> Option<String> {
    Some(get(stream, path, "").await?.1)
}

async fn soon<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(SOON, future)
        .await
        .expect("the surface answers or ends the connection")
}

async fn assert_echoes(stream: &mut impl Stream) {
    stream.write_all(b"frame").await.unwrap();
    stream.flush().await.unwrap();
    let mut back = [0u8; 5];
    soon(stream.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, b"frame");
}

async fn assert_ended(stream: &mut impl Stream) {
    let mut rest = [0u8; 16];
    let read = soon(stream.read(&mut rest)).await;
    assert!(!matches!(read, Ok(n) if n > 0), "still open: {read:?}");
}

async fn websocket(world: &World, credential: &str) -> impl Stream + use<> {
    let mut stream = world.session(credential).await;
    let upgrade = "Connection: Upgrade\r\nUpgrade: websocket\r\n";
    let (head, _) = get(&mut stream, "/ws", upgrade).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert_echoes(&mut stream).await;
    stream
}

// A session is decided under one mint.

#[tokio::test]
async fn a_change_of_mint_ends_the_session_without_serving_and_the_next_is_decided_afresh() {
    let world = World::start().await;
    let mut before = world.session(CAP).await;
    assert_eq!(body_of(&mut before, "/api/one").await.unwrap(), "real host");

    world.surface.mint_again("second", true);
    assert_eq!(body_of(&mut before, "/api/two").await, None);
    assert_eq!(world.forwarded.load(Ordering::SeqCst), 1);

    let mut after = world.session(CAP).await;
    assert_eq!(
        body_of(&mut after, "/api/two").await.unwrap(),
        "self-hosted"
    );
    assert_eq!(world.forwarded.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_first_redirected_connection_after_a_change_of_mint_is_served_under_the_new_one() {
    let world = World::start().await;
    let port = world.server.transparent_port().unwrap();
    world.surface.mint_again("second", true);
    let mut session = world.secure(dial(port).await).await.unwrap();
    assert_eq!(
        body_of(&mut session, "/api/two").await.unwrap(),
        "self-hosted"
    );
}

#[tokio::test]
async fn a_surface_that_fails_while_serving_is_answered_500_and_serves_on() {
    let world = World::start().await;
    world.surface.mint_again("second", true);
    let mut session = world.session(CAP).await;
    let (head, _) = get(&mut session, "/fails", "").await.unwrap();
    assert!(head.starts_with("HTTP/1.1 500"), "{head}");
    let mut next = world.session(CAP).await;
    assert_eq!(body_of(&mut next, "/api/two").await.unwrap(), "self-hosted");
    drop((session, next));
    soon(world.drain()).await.unwrap();
}

#[tokio::test]
async fn a_request_whose_login_cannot_be_told_is_answered_500_and_goes_nowhere() {
    let world = World::start().await;
    for path in ["/v1/unread", "/api/unread"] {
        let mut session = world.session(CAP).await;
        let (head, body) = get(&mut session, path, "").await.unwrap();
        assert!(head.starts_with("HTTP/1.1 500"), "{head}");
        assert_eq!(body, "");
    }
    assert_eq!(world.forwarded.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn only_the_surface_says_a_request_is_its_own_and_a_clients_token_is_kept() {
    let world = World::start().await;
    let claims = format!("{SELF_HOSTED_HEADER}: 1\r\n{AUTH_HEADER}: mine\r\n");
    let mut session = world.session(CAP).await;
    let (_, body) = get(&mut session, "/v1/messages", &claims).await.unwrap();
    assert_eq!(body, "token=mine owned=none");
    assert_eq!(
        body_of(&mut session, "/v1/messages").await.unwrap(),
        "token=cap owned=none"
    );

    world.surface.mint_again("second", true);
    let mut owned = world.session(CAP).await;
    assert_eq!(
        body_of(&mut owned, "/v1/messages").await.unwrap(),
        "token=cap owned=1"
    );
}

// What a launch's end takes with it.

#[tokio::test]
async fn a_launch_that_ends_takes_its_tunnels_sessions_and_websockets_and_no_others() {
    let world = World::start().await;
    let mut tunnel = world.tunnel(CAP).await;
    let mut session = world.session(CAP).await;
    let mut socket = websocket(&world, CAP).await;
    let mut others = websocket(&world, OTHER).await;
    assert_eq!(world.server.open_tunnels(), 4);

    world.end_launch("cap");
    assert_ended(&mut tunnel).await;
    assert_ended(&mut session).await;
    assert_ended(&mut socket).await;
    assert_echoes(&mut others).await;
    assert_eq!(world.server.open_tunnels(), 1);

    let (_, status) = world.connect("example.com:443", CAP).await;
    assert!(status.contains(" 407 "), "{status}");
}

#[tokio::test]
async fn an_upgrade_the_connection_header_does_not_ask_for_is_an_ordinary_request() {
    let world = World::start().await;
    let mut session = world.session(CAP).await;
    let (head, body) = get(&mut session, "/api/one", "Upgrade: h2c\r\n")
        .await
        .unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "real host");
}

// What a drain ends, and what it waits for.

#[tokio::test]
async fn a_drain_ends_sessions_and_websockets_and_waits_for_blind_tunnels() {
    let world = World::start().await;
    let redirected_port = world.server.transparent_port().unwrap();
    let mut tunnel = world.tunnel(CAP).await;
    let mut session = world.session(CAP).await;
    let mut socket = websocket(&world, CAP).await;
    let mut redirected = world.secure(dial(redirected_port).await).await.unwrap();

    let drain = world.drain();
    assert_ended(&mut session).await;
    assert_ended(&mut socket).await;
    assert_ended(&mut redirected).await;
    assert_echoes(&mut tunnel).await;
    assert!(!drain.is_finished());
    TcpListener::bind((Ipv4Addr::LOCALHOST, world.server.port()))
        .await
        .expect("the port is free for a successor");

    drop(tunnel);
    soon(drain).await.unwrap();
}

#[tokio::test]
async fn a_tunnel_whose_launch_ends_during_the_drain_is_ended() {
    let world = World::start().await;
    let mut tunnel = world.tunnel(CAP).await;
    let drain = world.drain();
    assert_echoes(&mut tunnel).await;
    world.end_launch("cap");
    assert_ended(&mut tunnel).await;
    soon(drain).await.unwrap();
}

#[tokio::test]
async fn a_connection_accepted_before_the_drain_still_gets_its_tunnel() {
    let world = World::start().await;
    let mut early = world.dial().await;
    // Reaching the port's listener is not being accepted from it; a later connection's answer shows this one was.
    let (_, status) = world.connect("example.com:443", "Basic none").await;
    assert!(status.contains(" 407 "), "{status}");
    let drain = world.drain();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let authority = format!("127.0.0.1:{}", world.echo_port);
    send_connect(&mut early, &authority, CAP).await;
    let head = soon(read_head(&mut early)).await.unwrap();
    assert!(head.contains(" 200 "), "{head}");
    assert_echoes(&mut early).await;
    assert!(!drain.is_finished());
    drop(early);
    soon(drain).await.unwrap();
}

#[tokio::test]
async fn a_connection_that_never_sends_its_head_cannot_hold_the_drain() {
    let world = World::start().await;
    let mut silent = world.dial().await;
    let (_, status) = world.connect("example.com:443", "Basic none").await;
    assert!(status.contains(" 407 "), "{status}");
    let drain = world.drain();
    let head = soon(read_head(&mut silent)).await.unwrap();
    assert!(head.contains(" 408 "), "{head}");
    soon(drain).await.unwrap();
}

#[tokio::test]
async fn a_session_opened_during_the_drain_is_answered_once_however_slowly_and_then_ended() {
    for path in ["/v1/slow", "/v1/messages"] {
        let world = World::start().await;
        let tunnel = world.tunnel(CAP).await;
        let mut early = world.dial().await;
        let (_, status) = world.connect("example.com:443", "Basic none").await;
        assert!(status.contains(" 407 "), "{status}");
        let drain = world.drain();
        tokio::time::sleep(Duration::from_millis(50)).await;
        send_connect(&mut early, &format!("{CONNECT_INTERCEPT_HOST}:443"), CAP).await;
        soon(read_head(&mut early)).await.unwrap();
        let mut session = world.secure(early).await.unwrap();

        let (head, body) = get(&mut session, path, "").await.unwrap();
        assert_eq!(body, "token=cap owned=none");
        assert!(
            head.to_ascii_lowercase().contains("connection: close"),
            "{head}"
        );
        assert_ended(&mut session).await;
        drop(tunnel);
        soon(drain).await.unwrap();
    }
}

#[tokio::test]
async fn a_session_opened_during_the_drain_that_asks_nothing_is_ended() {
    let world = World::start().await;
    let mut early = world.dial().await;
    let (_, status) = world.connect("example.com:443", "Basic none").await;
    assert!(status.contains(" 407 "), "{status}");
    let drain = world.drain();
    tokio::time::sleep(Duration::from_millis(50)).await;
    send_connect(&mut early, &format!("{CONNECT_INTERCEPT_HOST}:443"), CAP).await;
    soon(read_head(&mut early)).await.unwrap();
    let mut session = world.secure(early).await.unwrap();
    assert_ended(&mut session).await;
    soon(drain).await.unwrap();
}

// The targets a tunnel reaches.

#[tokio::test]
async fn a_tunnel_to_an_ipv6_literal_reaches_it() {
    let world = World::start().await;
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        echo(socket).await;
    });
    let (mut stream, status) = world.connect(&format!("[::1]:{port}"), CAP).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_echoes(&mut stream).await;
}
