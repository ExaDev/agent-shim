//! The hop through the headroom daemon when the daemon, its answer or the client fails: what the client is told, what the log says, and that no request is sent more than twice or left running for nobody.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_door::custody::CredentialCustody;
use agent_shim_door::headroom_routing::{
    HeadroomDecision, HeadroomHopDeps, HeadroomSocketTarget, ObservedResponse, apply_headroom_hop,
    empty_routing_setting,
};
use agent_shim_door::route::{ModelChoice, RoutedRequest, RoutedResponse, SessionIdentity};
use agent_shim_net::http_client::full_body;
use bytes::Bytes;
use http::{HeaderMap, Method};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

static SOCKETS: AtomicU32 = AtomicU32::new(0);

/// A response that keeps what it is given.
#[derive(Default)]
struct Kept {
    head: Mutex<Option<(u16, BTreeMap<String, String>)>>,
    body: Mutex<Vec<u8>>,
    ended: Mutex<Option<&'static str>>,
}

impl RoutedResponse for Kept {
    fn headers_sent(&self) -> bool {
        self.head.lock().unwrap().is_some()
    }
    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        *self.head.lock().unwrap() = Some((status, headers));
    }
    fn flush(&self) {}
    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.body.lock().unwrap().extend_from_slice(&chunk);
        Box::pin(async {})
    }
    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        *self.ended.lock().unwrap() = Some("ended");
        Box::pin(async {})
    }
    fn destroy(&self) {
        *self.ended.lock().unwrap() = Some("destroyed");
    }
    fn note_model_choice(&self, _: ModelChoice) {}
}

impl Kept {
    fn status(&self) -> Option<u16> {
        self.head
            .lock()
            .unwrap()
            .as_ref()
            .map(|(status, _)| *status)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body.lock().unwrap()).into_owned()
    }
}

/// How a daemon treats one connection once it has read the request.
#[derive(Clone, Copy)]
enum Does {
    /// Closes the connection with nothing said.
    Reset,
    /// Says these bytes, then closes.
    Says(&'static str),
    /// Holds the connection until the other side leaves.
    Waits,
}

struct Hop {
    deps: HeadroomHopDeps,
    received: Arc<AtomicUsize>,
    abandoned: Arc<AtomicUsize>,
    logged: Arc<Mutex<Vec<String>>>,
    socket: PathBuf,
}

impl Drop for Hop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn read_request(stream: &mut UnixStream) {
    let mut read = Vec::new();
    let mut piece = [0_u8; 4096];
    // Every request here ends with the body's closing brace.
    while !read.ends_with(b"}") {
        match stream.read(&mut piece).await {
            Ok(0) | Err(_) => return,
            Ok(count) => read.extend_from_slice(&piece[..count]),
        }
    }
}

/// A daemon that treats its connections as `script` says in turn, the last entry standing for every later one.
fn daemon(script: Vec<Does>) -> Hop {
    let socket = std::env::temp_dir().join(format!(
        "as-hop-{}-{}.sock",
        std::process::id(),
        SOCKETS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let received = Arc::new(AtomicUsize::new(0));
    let abandoned = Arc::new(AtomicUsize::new(0));
    tokio::spawn({
        let (received, abandoned) = (Arc::clone(&received), Arc::clone(&abandoned));
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                read_request(&mut stream).await;
                let at = received.fetch_add(1, Ordering::SeqCst);
                match script[at.min(script.len() - 1)] {
                    Does::Reset => {}
                    Does::Says(bytes) => {
                        let _ = stream.write_all(bytes.as_bytes()).await;
                    }
                    Does::Waits => {
                        let _ = stream.read(&mut [0_u8; 1]).await;
                        abandoned.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
    });
    let logged = Arc::new(Mutex::new(Vec::new()));
    let path = socket.to_string_lossy().into_owned();
    let deps = HeadroomHopDeps {
        headroom_socket: Arc::new(move || Some(HeadroomSocketTarget::SocketPath(path.clone()))),
        hop_secret: "hop-secret".to_owned(),
        custody: Arc::new(CredentialCustody::new()),
        log: {
            let logged = Arc::clone(&logged);
            Arc::new(move |line| logged.lock().unwrap().push(line.to_owned()))
        },
    };
    Hop {
        deps,
        received,
        abandoned,
        logged,
        socket,
    }
}

fn request(abort: watch::Receiver<bool>) -> RoutedRequest {
    RoutedRequest {
        method: Method::POST,
        url: "/v1/messages?beta=true".to_owned(),
        headers: HeaderMap::new(),
        body: full_body(r#"{"model":"m","messages":[]}"#),
        abort,
        session: SessionIdentity::default(),
        door_scoped: false,
    }
}

impl Hop {
    async fn send(&self) -> Arc<Kept> {
        let (_connected, abort) = watch::channel(false);
        let kept = Arc::new(Kept::default());
        apply_headroom_hop(
            request(abort),
            kept.clone(),
            None,
            &self.deps,
            |_| {},
            |_| {},
        )
        .await
        .unwrap();
        kept
    }

    fn logged(&self) -> Vec<String> {
        self.logged.lock().unwrap().clone()
    }
}

const WHOLE: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

#[tokio::test]
async fn a_hop_reset_before_any_answer_is_replayed_once_and_the_client_sees_no_error() {
    let hop = daemon(vec![Does::Reset, Does::Says(WHOLE)]);
    let kept = hop.send().await;
    assert_eq!((kept.status(), kept.text().as_str()), (Some(200), "ok"));
    assert_eq!(hop.received.load(Ordering::SeqCst), 2);
    let logged = hop.logged();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0]
            .contains("reset before the response started (POST /v1/messages, 27 request bytes)"),
        "{logged:?}"
    );
    assert!(logged[0].ends_with("replaying once"));
}

#[tokio::test]
async fn a_replay_that_is_reset_too_is_a_502_after_exactly_two_sends() {
    let hop = daemon(vec![Does::Reset]);
    let kept = hop.send().await;
    assert_eq!(kept.status(), Some(502));
    assert!(
        kept.text()
            .contains("agent-shim front door: the headroom daemon is unreachable (")
    );
    assert_eq!(hop.received.load(Ordering::SeqCst), 2);
    assert!(hop.logged()[1].contains(
        "(POST /v1/messages, before the response started, replay, client still waiting)"
    ));
}

#[tokio::test]
async fn an_answer_that_is_no_response_is_called_unreadable_and_not_unreachable() {
    let hop = daemon(vec![Does::Says("this is no HTTP response\r\n\r\n")]);
    let kept = hop.send().await;
    assert_eq!(kept.status(), Some(502));
    let message: Value = serde_json::from_str(&kept.text()).unwrap();
    let message = message["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("agent-shim front door: the headroom daemon sent a response the front door could not read ("),
        "{message}"
    );
}

#[tokio::test]
async fn an_answer_the_daemon_breaks_off_is_cut_short_for_the_client_and_logged() {
    let hop = daemon(vec![Does::Says(
        "HTTP/1.1 200 OK\r\ncontent-length: 50\r\n\r\nhalf",
    )]);
    let kept = hop.send().await;
    assert_eq!((kept.status(), kept.text().as_str()), (Some(200), "half"));
    assert_eq!(*kept.ended.lock().unwrap(), Some("destroyed"));
    assert_eq!(hop.received.load(Ordering::SeqCst), 1);
    assert!(hop.logged()[0].contains("ended mid-stream (POST /v1/messages)"));
}

#[tokio::test]
async fn the_daemons_work_stops_when_the_client_leaves_and_the_log_says_nobody_was_waiting() {
    let hop = daemon(vec![Does::Waits]);
    let (connected, abort) = watch::channel(false);
    let kept = Arc::new(Kept::default());
    let served = apply_headroom_hop(
        request(abort),
        kept.clone(),
        None,
        &hop.deps,
        |_| {},
        |_| {},
    );
    let leaving = async {
        while hop.received.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        connected.send_replace(true);
    };
    let (served, ()) = tokio::join!(served, leaving);
    served.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while hop.abandoned.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the daemon's connection is closed");
    let logged = hop.logged();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].contains(
            "(POST /v1/messages, before the response started, first attempt, client had gone)"
        ),
        "{logged:?}"
    );
    assert_eq!(hop.received.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_daemon_between_restarts_is_a_502_and_a_socket_the_door_will_not_trust_is_named() {
    for (target, says) in [
        (
            None,
            "agent-shim front door: the headroom daemon is restarting",
        ),
        (
            Some("another user owns it"),
            "agent-shim front door: refusing to send this request to headroom: another user owns it",
        ),
    ] {
        let mut hop = daemon(vec![Does::Says(WHOLE)]);
        hop.deps.headroom_socket =
            Arc::new(move || target.map(|why| HeadroomSocketTarget::Refused(why.to_owned())));
        let kept = hop.send().await;
        assert_eq!(kept.status(), Some(502));
        let body: Value = serde_json::from_str(&kept.text()).unwrap();
        assert_eq!(body["error"]["message"], says);
        assert_eq!(hop.received.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_session_keeps_its_routing_while_its_cache_is_warm_though_a_later_request_asks_otherwise()
{
    let decision = HeadroomDecision::new(Arc::new(empty_routing_setting));
    let ready = || -> Pin<Box<dyn Future<Output = bool> + Send>> { Box::pin(async { true }) };
    assert!(decision.decide(Some("s"), true, 1_000, ready()).await);
    // Unobserved, the next request is a fresh start and follows its own flag; observed with a warm cache, it does not.
    let warm = ObservedResponse {
        session_id: Some("s".to_owned()),
        started_at_ms: 1_000,
        lineage: None,
        via_headroom: true,
        ended_at_ms: 2_000,
        cache: Some(agent_shim_door::headroom_routing::CacheTokens {
            read_tokens: 10_000,
            written_tokens: 100,
            uncached_tokens: 10,
        }),
    };
    decision.observe(warm);
    assert!(decision.decide(Some("s"), false, 3_000, ready()).await);
}
