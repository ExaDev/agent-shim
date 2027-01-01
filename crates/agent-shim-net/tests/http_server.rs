//! What a listener finishes, and what it ends, when it drains or is closed, over real sockets.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use agent_shim_net::http_client::{ListenSource, channel_body, full_body};
use agent_shim_net::http_server::{HttpServerHandle, HttpServerHandler, start_http_server};
use agent_shim_net::x509::{generate_ca, mint_leaf, now_unix_secs};
use bytes::Bytes;
use http::Response;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};

/// The pieces of the body of an answer to `/held`, sent by the test.
type Pieces = mpsc::Sender<std::io::Result<Bytes>>;

struct World {
    server: Arc<HttpServerHandle>,
    held: Pieces,
}

impl World {
    async fn start(tls: bool) -> Self {
        let (held, body) = mpsc::channel(1);
        let body = Arc::new(Mutex::new(Some(body)));
        let handler: HttpServerHandler = Arc::new(move |request, _, _| {
            let body = Arc::clone(&body);
            Box::pin(async move {
                match request.uri().path() {
                    "/held" => Response::new(channel_body(body.lock().await.take().unwrap())),
                    "/fails" => panic!("the handler failed"),
                    _ => Response::new(full_body("ok")),
                }
            })
        });
        let now = now_unix_secs();
        let leaf = mint_leaf(&generate_ca(now).unwrap(), &["127.0.0.1"], now).unwrap();
        let source = ListenSource::PreferredPort(None);
        let server = start_http_server(source, tls.then_some(&leaf), handler).await;
        Self {
            server: Arc::new(server.unwrap()),
            held,
        }
    }

    /// Opens a connection the server has accepted.
    async fn open(&self) -> TcpStream {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.server.port()));
        let stream = TcpStream::connect(address).await.unwrap();
        // Reaching the port's listener is not being accepted from it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream
    }

    fn drain(&self) -> tokio::task::JoinHandle<()> {
        let server = Arc::clone(&self.server);
        tokio::spawn(async move { server.drain().await })
    }
}

async fn soon<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the server answers or ends the connection")
}

async fn ask(stream: &mut TcpStream, path: &str) {
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
}

/// Reads until what was received ends with `end`.
async fn until(stream: &mut TcpStream, end: &str) -> String {
    let mut text = String::new();
    while !text.ends_with(end) {
        let byte = soon(stream.read_u8()).await.unwrap();
        text.push(char::from(byte));
    }
    text
}

/// Everything received before the server ends the connection.
async fn rest(stream: &mut TcpStream) -> String {
    let mut text = Vec::new();
    let _ = soon(stream.read_to_end(&mut text)).await;
    String::from_utf8(text).unwrap()
}

#[tokio::test]
async fn a_drain_frees_the_port_and_waits_for_the_answer_under_way() {
    let world = World::start(false).await;
    let mut stream = world.open().await;
    ask(&mut stream, "/held").await;
    let piece = |text: &'static str| Ok(Bytes::from_static(text.as_bytes()));
    world.held.send(piece("first")).await.unwrap();
    until(&mut stream, "first\r\n").await;

    let drain = world.drain();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!drain.is_finished());
    TcpListener::bind((Ipv4Addr::LOCALHOST, world.server.port()))
        .await
        .expect("the port is free for a successor");
    world.held.send(piece("second")).await.unwrap();
    until(&mut stream, "second\r\n").await;
    drop(world.held);
    rest(&mut stream).await;
    soon(drain).await.unwrap();
}

#[tokio::test]
async fn a_connection_accepted_before_the_drain_has_its_first_request_answered() {
    let world = World::start(false).await;
    let mut early = world.open().await;
    let drain = world.drain();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!drain.is_finished());
    ask(&mut early, "/").await;
    let answer = rest(&mut early).await.to_ascii_lowercase();
    assert!(answer.starts_with("http/1.1 200"), "{answer:?}");
    assert!(answer.contains("connection: close"), "{answer}");
    soon(drain).await.unwrap();
}

#[tokio::test]
async fn an_idle_connection_is_ended_by_the_drain() {
    let world = World::start(false).await;
    let mut idle = world.open().await;
    ask(&mut idle, "/").await;
    until(&mut idle, "ok").await;
    let drain = world.drain();
    assert_eq!(rest(&mut idle).await, "");
    soon(drain).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_asks_nothing_cannot_hold_the_drain() {
    for tls in [false, true] {
        let world = World::start(tls).await;
        let _silent = world.open().await;
        let drain = world.drain();
        let waited = tokio::time::timeout(Duration::from_secs(600), drain);
        waited.await.expect("the drain ends").unwrap();
    }
}

#[tokio::test]
async fn closing_ends_every_connection_at_once() {
    for tls in [false, true] {
        let world = World::start(tls).await;
        let mut silent = world.open().await;
        let mut streams = Vec::new();
        if !tls {
            let mut answering = world.open().await;
            ask(&mut answering, "/held").await;
            until(&mut answering, "\r\n\r\n").await;
            streams.push(answering);
        }
        soon(world.server.close()).await;
        assert_eq!(rest(&mut silent).await, "");
        for mut stream in streams {
            rest(&mut stream).await;
        }
    }
}

#[tokio::test]
async fn a_handler_that_fails_is_answered_500_and_holds_nothing_up() {
    let world = World::start(false).await;
    let mut stream = world.open().await;
    ask(&mut stream, "/fails").await;
    let answer = until(&mut stream, "\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
    let mut next = world.open().await;
    ask(&mut next, "/").await;
    until(&mut next, "ok").await;
    soon(world.drain()).await.unwrap();
}
