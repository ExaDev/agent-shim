//! Listener handle adapters, pre-pipeline `/healthz` + API dispatch, legacy `x-claude-use-*`
//! header aliasing, load-weighted start health polling, and peer-PID attribution
//! matching `src/frontdoor/server.ts` and `src/frontdoor/peerProcess.ts`.

use std::future::Future;
#[cfg(unix)]
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use agent_shim_net::connect::ConnectServerHandle;
use agent_shim_net::http_client::{BoxBody, full_body};
use agent_shim_net::http_server::{HttpServerHandle, HttpServerHandler};
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use serde_json::json;
use tokio::sync::watch;

use crate::watchdog::{MachineLoadReading, processor_share};

/// Processor-time budget allocated to start-up health probes (`HEALTH_START_BUDGET_MS = 5_000`).
pub const HEALTH_START_BUDGET_MS: u64 = 5_000;
/// Delay between start-up health retries (`HEALTH_RETRY_MS = 50`).
pub const HEALTH_RETRY_MS: u64 = 50;

const WIRE_HEADER_PREFIX: &str = "x-agent-shim-";
const LEGACY_WIRE_HEADER_PREFIX: &str = "x-claude-use-";

/// Uniform lifecycle interface over all three listening surfaces (provider, CONNECT, direct).
pub trait FrontDoorListenerHandle: Send + Sync {
    /// Bound `127.0.0.1` port.
    fn port(&self) -> u16;
    /// Clones the listening socket FD for `SIGUSR2` handover while still accepting.
    #[cfg(unix)]
    fn clone_listening_fd(&self) -> Pin<Box<dyn Future<Output = io::Result<OwnedFd>> + Send + '_>>;
    /// Stops accepting immediately and lets in-flight work complete (HTTPS requests / blind tunnels).
    fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// Stops accepting and terminates every open connection immediately.
    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl FrontDoorListenerHandle for HttpServerHandle {
    fn port(&self) -> u16 {
        Self::port(self)
    }

    #[cfg(unix)]
    fn clone_listening_fd(&self) -> Pin<Box<dyn Future<Output = io::Result<OwnedFd>> + Send + '_>> {
        Box::pin(Self::clone_listening_fd(self))
    }

    fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(Self::drain(self))
    }

    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(Self::close(self))
    }
}

impl FrontDoorListenerHandle for ConnectServerHandle {
    fn port(&self) -> u16 {
        Self::port(self)
    }

    #[cfg(unix)]
    fn clone_listening_fd(&self) -> Pin<Box<dyn Future<Output = io::Result<OwnedFd>> + Send + '_>> {
        Box::pin(Self::clone_listening_fd(self))
    }

    fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(Self::drain(self))
    }

    fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(Self::close(self))
    }
}

/// Request handler for secondary pre-pipeline HTTP surfaces mounted on frontdoor listeners.
pub type PrePipelineHandler = Arc<
    dyn Fn(
            Request<BoxBody>,
            SocketAddr,
            watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = Option<Response<BoxBody>>> + Send>>
        + Send
        + Sync,
>;

/// Secondary pre-pipeline HTTP surface (e.g. oRPC/REST control API, RC control routes, RC web client).
#[derive(Clone)]
pub struct PrePipelineSurface {
    pub path_prefix: String,
    pub handle: PrePipelineHandler,
}

impl std::fmt::Debug for PrePipelineSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrePipelineSurface")
            .field("path_prefix", &self.path_prefix)
            .finish_non_exhaustive()
    }
}

/// Renames every `x-claude-use-*` header to `x-agent-shim-*` unless the canonical header already
/// exists, removing all legacy header names in place, matching `aliasLegacyWireHeaders`.
pub fn alias_legacy_header_map(headers: &mut HeaderMap) {
    let legacy_names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(LEGACY_WIRE_HEADER_PREFIX))
        .cloned()
        .collect();
    if legacy_names.is_empty() {
        return;
    }
    let mut additions: Vec<(HeaderName, HeaderValue)> = Vec::new();
    for legacy_name in &legacy_names {
        let Some(rest) = legacy_name.as_str().strip_prefix(LEGACY_WIRE_HEADER_PREFIX) else {
            continue;
        };
        let Ok(canonical_name) =
            HeaderName::from_bytes(format!("{WIRE_HEADER_PREFIX}{rest}").as_bytes())
        else {
            continue;
        };
        if !headers.contains_key(&canonical_name) {
            for val in headers.get_all(legacy_name) {
                additions.push((canonical_name.clone(), val.clone()));
            }
        }
    }
    for legacy_name in legacy_names {
        headers.remove(&legacy_name);
    }
    for (name, val) in additions {
        headers.append(name, val);
    }
}

/// Builds an [`HttpServerHandler`] implementing `createFrontDoorServer` dispatch order:
/// 1. `GET /healthz` (exact path + no query) -> `200 text/plain "ok"`.
/// 2. Matching `surfaces` by `path_prefix` (`None` -> `404 {"error":"no such API procedure: ..."}`).
/// 3. Alias `x-claude-use-*` headers -> `pipeline`.
#[must_use]
pub fn build_frontdoor_http_handler(
    surfaces: Vec<PrePipelineSurface>,
    pipeline: HttpServerHandler,
) -> HttpServerHandler {
    Arc::new(move |mut req, peer_addr, disc| {
        let surfaces = surfaces.clone();
        let pipeline = Arc::clone(&pipeline);
        Box::pin(async move {
            let url = req.uri().to_string();
            if req.method() == Method::GET && url == "/healthz" {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, HeaderValue::from_static("text/plain"))
                    .body(full_body("ok"))
                    .unwrap_or_else(|_| Response::new(full_body("ok")));
            }
            for surface in &surfaces {
                if url.starts_with(&surface.path_prefix) {
                    if let Some(resp) = (surface.handle)(req, peer_addr, disc).await {
                        return resp;
                    }
                    let err_json = json!({
                        "error": format!("no such API procedure: {url}"),
                    });
                    return Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                        .body(full_body(err_json.to_string()))
                        .unwrap_or_else(|_| {
                            Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(full_body("{}"))
                                .expect("status 404")
                        });
                }
            }
            alias_legacy_header_map(req.headers_mut());
            pipeline(req, peer_addr, disc).await
        })
    })
}

/// Waits for a newly bound listener's health probe to pass within a host-load-weighted budget
/// matching `awaitStartHealth` in `src/frontdoor/server.ts`.
///
/// # Errors
///
/// Returns an error naming `listen_label` and `HEALTH_START_BUDGET_MS` when all retries fail.
pub async fn await_start_health<F, Fut, S, SFut>(
    mut probe: F,
    mut sleep: S,
    read_load: impl Fn() -> MachineLoadReading,
    listen_label: &str,
) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let mut accumulated_ms = 0.0_f64;
    let budget_ms = HEALTH_START_BUDGET_MS as f64;
    let retry_dur = Duration::from_millis(HEALTH_RETRY_MS);

    loop {
        if probe().await {
            return Ok(());
        }
        let share = processor_share(read_load());
        accumulated_ms += (HEALTH_RETRY_MS as f64) * share;
        if accumulated_ms >= budget_ms {
            return Err(format!(
                "the listener bound on {listen_label}, yet did not answer its own health probe within {HEALTH_START_BUDGET_MS}ms of processor time"
            ));
        }
        sleep(retry_dur).await;
    }
}

/// Attributes the remote process holding `client_port` on loopback connecting to `server_port`,
/// returning `None` if unavailable or on non-Unix platforms.
#[must_use]
pub fn peer_pid_for_port(client_port: u16, server_port: u16) -> Option<u32> {
    #[cfg(unix)]
    {
        agent_shim_os::process::peer_pid_of_local_port(client_port, server_port)
    }
    #[cfg(not(unix))]
    {
        let _ = (client_port, server_port);
        None
    }
}

/// Returns ancestor `(pid, comm, ppid)` chain starting from `pid` for transparent-surface attribution.
#[must_use]
pub fn ancestor_pids(pid: u32, max_depth: usize) -> Vec<u32> {
    #[cfg(unix)]
    {
        agent_shim_os::process::walk_ancestors(pid, max_depth)
            .into_iter()
            .map(|a| a.pid)
            .collect()
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, max_depth);
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shim_net::http_client::empty_body;

    #[test]
    fn alias_legacy_headers_renames_legacy_and_keeps_canonical() {
        let mut map = HeaderMap::new();
        map.insert("x-claude-use-identity", HeaderValue::from_static("id-old"));
        map.insert("x-claude-use-provider", HeaderValue::from_static("old-p"));
        map.insert("x-agent-shim-provider", HeaderValue::from_static("new-p"));
        map.insert("x-other", HeaderValue::from_static("keep"));
        alias_legacy_header_map(&mut map);

        assert!(map.get("x-claude-use-identity").is_none());
        assert!(map.get("x-claude-use-provider").is_none());
        assert_eq!(map.get("x-agent-shim-identity").unwrap(), "id-old");
        assert_eq!(map.get("x-agent-shim-provider").unwrap(), "new-p");
        assert_eq!(map.get("x-other").unwrap(), "keep");
    }

    #[tokio::test]
    async fn pre_pipeline_handler_serves_healthz_surfaces_and_404s() {
        let surface = PrePipelineSurface {
            path_prefix: "/__agent-shim/orpc/".to_owned(),
            handle: Arc::new(|req, _, _| {
                Box::pin(async move {
                    (req.uri().path() == "/__agent-shim/orpc/ping")
                        .then(|| Response::new(full_body("pong")))
                })
            }),
        };
        let pipeline: HttpServerHandler = Arc::new(|req, _, _| {
            Box::pin(async move {
                let id = req
                    .headers()
                    .get("x-agent-shim-identity")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("none");
                Response::new(full_body(format!("pipe:{id}")))
            })
        });

        let handler = build_frontdoor_http_handler(vec![surface], pipeline);
        let (_, disc) = watch::channel(false);
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

        let h_resp = handler(
            Request::builder()
                .uri("/healthz")
                .body(empty_body())
                .unwrap(),
            addr,
            disc.clone(),
        )
        .await;
        assert_eq!(h_resp.status(), StatusCode::OK);

        let api_ok = handler(
            Request::builder()
                .uri("/__agent-shim/orpc/ping")
                .body(empty_body())
                .unwrap(),
            addr,
            disc.clone(),
        )
        .await;
        assert_eq!(api_ok.status(), StatusCode::OK);

        let api_miss = handler(
            Request::builder()
                .uri("/__agent-shim/orpc/missing")
                .body(empty_body())
                .unwrap(),
            addr,
            disc.clone(),
        )
        .await;
        assert_eq!(api_miss.status(), StatusCode::NOT_FOUND);

        let pipe_resp = handler(
            Request::builder()
                .uri("/v1/messages")
                .header("x-claude-use-identity", "legacy-id")
                .body(empty_body())
                .unwrap(),
            addr,
            disc,
        )
        .await;
        assert_eq!(pipe_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn await_start_health_succeeds_and_scales_budget_on_load() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a1 = Arc::clone(&attempts);
        await_start_health(
            move || {
                let n = a1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { n >= 2 }
            },
            |_| async {},
            || MachineLoadReading {
                load_average: 1.0,
                cpus: 4,
            },
            "127.0.0.1:47000",
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

        let err = await_start_health(
            || async { false },
            |_| async {},
            || MachineLoadReading {
                load_average: 1.0,
                cpus: 4,
            },
            "127.0.0.1:47000",
        )
        .await
        .unwrap_err();
        assert!(err.contains("127.0.0.1:47000"));
    }
}
