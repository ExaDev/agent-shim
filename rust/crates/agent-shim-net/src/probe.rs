//! Native async & sync frontdoor health, catalogue refresh, listener accept, and
//! batch address-reachability probes replacing Node `worker_threads` (`src/frontdoor/probe.ts`).

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

use crate::dial::{
    DOOR_SOURCE_PORT_COUNT, DOOR_SOURCE_PORT_END, DOOR_SOURCE_PORT_START, DoorDialer,
    SourcePortRange, connect_failure,
};
use crate::dns::DoorLookup;
use crate::http_client::{HttpTarget, PooledHttpClient};

/// Default frontdoor / address probe timeout (`PROBE_TIMEOUT_MS = 2_000`).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum concurrent address probes in one batch (`DOOR_SOURCE_PORT_COUNT / 100 = 10`).
pub const MAX_CONCURRENT_PROBES: usize = DOOR_SOURCE_PORT_COUNT / 100;
/// Spread multiplier separating batch probe start offsets across processes.
pub const PORT_BASE_SPREAD: usize = 389;

/// Outcome of probing a listener or upstream address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenerVerdict {
    Ok,
    Failed { reason: String },
}

impl ListenerVerdict {
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }

    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ok => None,
            Self::Failed { reason } => Some(reason),
        }
    }
}

/// Target address and per-probe timeout for [`probe_addresses_accept`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AddressProbeTarget {
    pub host: String,
    pub port: u16,
    pub timeout: Duration,
}

/// Authenticates the frontdoor provider HTTPS listener (`GET /healthz`, chaining strictly
/// to `ca_pem` for `127.0.0.1`, body == `"ok"`).
pub async fn probe_front_door(port: u16, ca_pem: &str, timeout: Duration) -> ListenerVerdict {
    let Ok(lookup) = DoorLookup::system() else {
        // Fallback lookup for loopback IP literals doesn't touch system DNS anyway.
        let dummy = DoorLookup::with_custom_resolver(|_| async { Ok(Vec::new()) });
        return probe_front_door_with_lookup(port, ca_pem, timeout, Arc::new(dummy)).await;
    };
    probe_front_door_with_lookup(port, ca_pem, timeout, Arc::new(lookup)).await
}

async fn probe_front_door_with_lookup(
    port: u16,
    ca_pem: &str,
    timeout: Duration,
    lookup: Arc<DoorLookup>,
) -> ListenerVerdict {
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    let client = PooledHttpClient::new(dialer);
    let mut target = HttpTarget::https("127.0.0.1", port);
    target.ca_only = true;
    target.extra_ca_pems = vec![ca_pem.to_owned()];

    match tokio::time::timeout(
        timeout,
        client.send_bytes(
            &target,
            Method::GET,
            "/healthz",
            HeaderMap::new(),
            Bytes::new(),
        ),
    )
    .await
    {
        Ok(Ok((status, _, body))) if status == StatusCode::OK && body.as_ref() == b"ok" => {
            ListenerVerdict::Ok
        }
        Ok(Ok((status, _, _))) => ListenerVerdict::Failed {
            reason: format!(
                "the listener answered its health probe with HTTP {}",
                status.as_u16()
            ),
        },
        Ok(Err(err)) => ListenerVerdict::Failed {
            reason: err.to_string(),
        },
        Err(_) => ListenerVerdict::Failed {
            reason: format!("no answer within {}ms", timeout.as_millis()),
        },
    }
}

/// Triggers an authenticated catalogue keeper refresh through the frontdoor control API.
pub async fn request_catalogue_refresh(
    port: u16,
    ca_pem: &str,
    token: &str,
    timeout: Duration,
) -> ListenerVerdict {
    let lookup = Arc::new(DoorLookup::with_custom_resolver(|_| async {
        Ok(Vec::new())
    }));
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    let client = PooledHttpClient::new(dialer);
    let mut target = HttpTarget::https("127.0.0.1", port);
    target.ca_only = true;
    target.extra_ca_pems = vec![ca_pem.to_owned()];

    let mut headers = HeaderMap::new();
    let Ok(val) = HeaderValue::from_str(&format!("Bearer {token}")) else {
        return ListenerVerdict::Failed {
            reason: "invalid bearer token header value".to_owned(),
        };
    };
    headers.insert(AUTHORIZATION, val);

    match tokio::time::timeout(
        timeout,
        client.send_bytes(
            &target,
            Method::POST,
            "/__agent-shim/orpc/rest/frontdoor/catalogues/refresh",
            headers,
            Bytes::new(),
        ),
    )
    .await
    {
        Ok(Ok((status, _, _))) if status == StatusCode::OK => ListenerVerdict::Ok,
        Ok(Ok((status, _, _))) => ListenerVerdict::Failed {
            reason: format!(
                "catalogue refresh request returned HTTP {}",
                status.as_u16()
            ),
        },
        Ok(Err(err)) => ListenerVerdict::Failed {
            reason: err.to_string(),
        },
        Err(_) => ListenerVerdict::Failed {
            reason: format!("no answer within {}ms", timeout.as_millis()),
        },
    }
}

/// Probes whether `127.0.0.1:{port}` accepts a TCP connection within `timeout`, closing
/// immediately upon connect (no request is written).
pub async fn probe_listener_accept(port: u16, timeout: Duration) -> ListenerVerdict {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => {
            drop(stream);
            ListenerVerdict::Ok
        }
        Ok(Err(err)) => ListenerVerdict::Failed {
            reason: connect_failure(&err, addr).probe_reason(),
        },
        Err(_) => ListenerVerdict::Failed {
            reason: format!("no connection accepted within {}ms", timeout.as_millis()),
        },
    }
}

/// Deduplicates `targets` by `(host, port, timeout)` and checks TCP reachability concurrently
/// (up to [`MAX_CONCURRENT_PROBES`] at once) using the door's own [`DoorDialer`] and spread
/// source-port offsets, returning verdicts in the original `targets` order.
pub async fn probe_addresses_accept(
    targets: &[AddressProbeTarget],
    lookup: Arc<DoorLookup>,
    port_base: Option<usize>,
) -> Vec<ListenerVerdict> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut unique_index = HashMap::new();
    let mut unique = Vec::new();
    let mut map_idx = Vec::with_capacity(targets.len());
    for target in targets {
        let idx = *unique_index.entry(target.clone()).or_insert_with(|| {
            let next = unique.len();
            unique.push(target.clone());
            next
        });
        map_idx.push(idx);
    }

    let base = port_base.unwrap_or_else(|| {
        (std::process::id() as usize).saturating_mul(PORT_BASE_SPREAD) % DOOR_SOURCE_PORT_COUNT
    });
    let stride = (DOOR_SOURCE_PORT_COUNT / unique.len()).max(1);
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES.max(1)));
    let results = Arc::new(tokio::sync::Mutex::new(BTreeMap::new()));

    let mut handles = Vec::with_capacity(unique.len());
    for (idx, target) in unique.into_iter().enumerate() {
        let sem = Arc::clone(&semaphore);
        let lookup_ref = Arc::clone(&lookup);
        let results_ref = Arc::clone(&results);
        let offset = (base + idx * stride) % DOOR_SOURCE_PORT_COUNT;
        #[allow(clippy::cast_possible_truncation)]
        let first_port = DOOR_SOURCE_PORT_START + (offset as u16);

        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                return;
            };
            let ports = Arc::new(SourcePortRange::with_first(
                DOOR_SOURCE_PORT_START,
                DOOR_SOURCE_PORT_END,
                first_port,
            ));
            let dialer = DoorDialer::new(ports, lookup_ref);
            let verdict = match tokio::time::timeout(
                target.timeout,
                dialer.dial_tcp(&target.host, target.port),
            )
            .await
            {
                Ok(Ok(stream)) => {
                    drop(stream);
                    ListenerVerdict::Ok
                }
                Ok(Err(err)) => ListenerVerdict::Failed {
                    reason: err.probe_reason(),
                },
                Err(_) => ListenerVerdict::Failed {
                    reason: format!(
                        "no connection accepted within {}ms",
                        target.timeout.as_millis()
                    ),
                },
            };
            results_ref.lock().await.insert(idx, verdict);
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let settled = results.lock().await;
    map_idx
        .into_iter()
        .map(|i| {
            settled
                .get(&i)
                .cloned()
                .unwrap_or_else(|| ListenerVerdict::Failed {
                    reason: "the batch probe settled no verdict for one of its targets".to_owned(),
                })
        })
        .collect()
}

fn run_sync<F: std::future::Future>(fut: F) -> F::Output {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return tokio::task::block_in_place(|| handle.block_on(fut));
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio probe runtime build");
    rt.block_on(fut)
}

/// Synchronous wrapper over [`probe_front_door`] for synchronous CLI/doctor callers.
#[must_use]
pub fn probe_front_door_sync(port: u16, ca_pem: &str, timeout: Duration) -> ListenerVerdict {
    run_sync(probe_front_door(port, ca_pem, timeout))
}

/// Synchronous wrapper over [`request_catalogue_refresh`].
#[must_use]
pub fn request_catalogue_refresh_sync(
    port: u16,
    ca_pem: &str,
    token: &str,
    timeout: Duration,
) -> ListenerVerdict {
    run_sync(request_catalogue_refresh(port, ca_pem, token, timeout))
}

/// Synchronous wrapper over [`probe_listener_accept`].
#[must_use]
pub fn probe_listener_accept_sync(port: u16, timeout: Duration) -> ListenerVerdict {
    run_sync(probe_listener_accept(port, timeout))
}

/// Synchronous wrapper over [`probe_addresses_accept`].
#[must_use]
pub fn probe_addresses_accept_sync(
    targets: &[AddressProbeTarget],
    lookup: Arc<DoorLookup>,
    port_base: Option<usize>,
) -> Vec<ListenerVerdict> {
    run_sync(probe_addresses_accept(targets, lookup, port_base))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::full_body;
    use crate::tls::server_config_for_leaf;
    use crate::x509::{generate_ca, mint_leaf, now_unix_secs};
    use hyper::Request;
    use hyper::Response;
    use hyper::body::Incoming;
    use hyper::server::conn::http1 as server_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    #[tokio::test]
    async fn probe_front_door_authenticates_ca_status_and_timeout() {
        let now = now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let other_ca = generate_ca(now).unwrap();
        let leaf = mint_leaf(&ca, &["127.0.0.1"], now).unwrap();
        let acc = TlsAcceptor::from(server_config_for_leaf(&leaf, &[]).unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let acc = acc.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acc.accept(sock).await {
                        let _ = server_http1::Builder::new()
                            .serve_connection(
                                TokioIo::new(tls),
                                service_fn(|req: Request<Incoming>| async move {
                                    if req.uri().path() == "/healthz" {
                                        Ok::<_, Infallible>(Response::new(full_body("ok")))
                                    } else {
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(503)
                                                .body(full_body("bad"))
                                                .unwrap(),
                                        )
                                    }
                                }),
                            )
                            .await;
                    }
                });
            }
        });

        assert_eq!(
            probe_front_door(port, &ca.cert_pem, PROBE_TIMEOUT).await,
            ListenerVerdict::Ok
        );
        assert!(
            probe_front_door(port, &other_ca.cert_pem, PROBE_TIMEOUT)
                .await
                .reason()
                .is_some()
        );
        assert_eq!(
            probe_listener_accept(port, PROBE_TIMEOUT).await,
            ListenerVerdict::Ok
        );
    }

    #[tokio::test]
    async fn probe_addresses_accept_dedups_identical_targets_and_preserves_order() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                drop(s);
            }
        });
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);

        let dns_calls = Arc::new(AtomicUsize::new(0));
        let dns_calls_ref = Arc::clone(&dns_calls);
        let lookup = Arc::new(DoorLookup::with_custom_resolver(move |_| {
            dns_calls_ref.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![Ipv4Addr::LOCALHOST]) }
        }));

        let targets = vec![
            AddressProbeTarget {
                host: "provider.example".to_owned(),
                port: open_port,
                timeout: PROBE_TIMEOUT,
            },
            AddressProbeTarget {
                host: "provider.example".to_owned(),
                port: closed_port,
                timeout: PROBE_TIMEOUT,
            },
            AddressProbeTarget {
                host: "provider.example".to_owned(),
                port: open_port,
                timeout: PROBE_TIMEOUT,
            },
        ];
        let verdicts = probe_addresses_accept(&targets, lookup, Some(200)).await;
        assert_eq!(verdicts.len(), 3);
        assert!(verdicts[0].is_ok());
        assert!(!verdicts[1].is_ok());
        assert!(verdicts[2].is_ok());
        assert_eq!(dns_calls.load(Ordering::SeqCst), 2);
    }
}
