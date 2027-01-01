//! Serving the HTTP a terminated session carries, for as long as what was decided about the session holds.

use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use http::header::{CONNECTION, HeaderValue, UPGRADE};
use http::{HeaderMap, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;

use super::ledger::Cancelled;
use super::{ServerState, response_with_status_and_close, serve_host_http_request};
use crate::http_client::BoxBody;

/// What a terminated session was decided to be when it opened.
#[derive(Clone)]
pub(super) struct Session {
    pub(super) host: String,
    pub(super) capability: Option<String>,
    pub(super) is_owned: bool,
    /// The self-hosted mint the decision was made under.
    pub(super) generation: String,
}

/// The byte channel an accepted upgrade becomes, which its session runs in place of the HTTP it replaces.
type Relay = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Where a request leaves the relay its connection is to become.
#[derive(Clone, Default)]
pub(super) struct RelaySlot(Arc<Mutex<Option<Relay>>>);

impl RelaySlot {
    pub(super) fn fill(&self, relay: impl Future<Output = ()> + Send + 'static) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::pin(relay));
    }

    fn take(&self) -> Option<Relay> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// The mint changed since the session was decided, so the request on it is not answered.
#[derive(Debug)]
struct SessionEnded;

impl std::fmt::Display for SessionEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the session was decided under an earlier mint")
    }
}

impl std::error::Error for SessionEnded {}

/// Whether the client asks for its connection to change protocol, which takes an `Upgrade` header that the `Connection` header names.
pub(super) fn asks_to_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(UPGRADE)
        && headers
            .get_all(CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

/// Answers one request, with 500 when serving it panicked, so the requests and sessions beside it are served on.
async fn answer(
    state: Arc<ServerState>,
    session: Session,
    relay: RelaySlot,
    req: Request<BoxBody>,
) -> Result<Response<BoxBody>, SessionEnded> {
    if state.current_generation() != session.generation {
        return Err(SessionEnded);
    }
    let failed = format!(
        "connect: serving {} on {} failed",
        req.method(),
        session.host
    );
    let mut serving = Box::pin(serve_host_http_request(
        Arc::clone(&state),
        session,
        relay,
        req,
    ));
    let answered = poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| serving.as_mut().poll(cx))).unwrap_or_else(|_| {
            state.log(&failed);
            Poll::Ready(response_with_status_and_close(500))
        })
    });
    let mut answered = answered.await;
    if state.ledger.is_retiring() && answered.status() != StatusCode::SWITCHING_PROTOCOLS {
        let headers = answered.headers_mut();
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
    }
    Ok(answered)
}

/// Serves a terminated session until it ends or `cancelled` resolves. One that opens while the surface drains is answered once, however long that answer takes, and then ended, so the client's next request reaches the successor.
pub(super) async fn serve_parsed_tls_session<S>(
    state: Arc<ServerState>,
    tls_stream: S,
    session: Session,
    mut cancelled: Cancelled,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let retiring = state.ledger.is_retiring();
    let deadline = tokio::time::sleep(state.config.limits.head_deadline);
    tokio::pin!(deadline);
    let requested = Arc::new(Notify::new());
    let relay = RelaySlot::default();

    let (upgraded, request_seen) = (relay.clone(), Arc::clone(&requested));
    let service = service_fn(move |incoming: Request<Incoming>| {
        request_seen.notify_one();
        // `map` keeps the request's `OnUpgrade` extension.
        let req = incoming.map(|body| {
            BoxBody::new(http_body_util::BodyExt::map_err(
                body,
                std::io::Error::other,
            ))
        });
        answer(Arc::clone(&state), session.clone(), upgraded.clone(), req)
    });
    let http = server_http1::Builder::new()
        .serve_connection(TokioIo::new(tls_stream), service)
        .with_upgrades();
    tokio::pin!(http);

    let mut awaiting_request = retiring;
    loop {
        tokio::select! {
            _ = &mut http => break,
            _ = &mut cancelled => return,
            () = &mut deadline, if awaiting_request => return,
            () = requested.notified(), if awaiting_request => {
                awaiting_request = false;
                http.as_mut().graceful_shutdown();
            }
        }
    }
    if let Some(pump) = relay.take() {
        tokio::select! {
            () = pump => {}
            _ = &mut cancelled => {}
            () = &mut deadline, if retiring => {}
        }
    }
}
