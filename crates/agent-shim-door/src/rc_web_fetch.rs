//! SSRF-hardened Remote Control worker web-fetch proxy matching `src/frontdoor/rcWebFetch.ts`.
//!
//! Enforces the CLI proxy client's own reader limits (`12 MiB` body cap, `40 s` overall deadline,
//! `20` redirect hop limit), readable-text content-type gating, and private-address blocking
//! (RFC 1918, loopback, CGNAT `100.64/10`, link-local, unique-local, multicast, v4-mapped IPv6)
//! unless `AGENT_SHIM_FRONTDOOR_RC_SELF_HOST_WEB_FETCH_ALLOW_PRIVATE=1` is set on the door.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use agent_shim_host::{ParsedWebUrl, parse_web_url, resolve_web_url};
use agent_shim_net::http_client::{BoxBody, HttpTarget, PooledHttpClient, empty_body};
use http::{Method, Request, header};
use http_body_util::BodyExt;

/// Largest response body the Claude Code web-fetch proxy client reads (`12 MiB`).
pub const RC_WEB_FETCH_MAX_BYTES: usize = 12_582_912;

/// Overall per-fetch deadline matching the CLI's `timeout: 40000`.
pub const RC_WEB_FETCH_DEADLINE_MS: u64 = 40_000;

/// Maximum redirect hops followed for one fetch (`undici` default = 20).
pub const RC_WEB_FETCH_MAX_REDIRECTS: usize = 20;

/// Environment variable lifting the private-address refusal on internal/test doors.
pub const RC_WEB_FETCH_ALLOW_PRIVATE_ENV: &str =
    "AGENT_SHIM_FRONTDOOR_RC_SELF_HOST_WEB_FETCH_ALLOW_PRIVATE";

const WEB_FETCH_USER_AGENT: &str = "agent-shim-frontdoor";
const ERROR_PREFIX: &str = "web_fetch_";

const V4_THIS_NETWORK_OCTET: u8 = 0;
const V4_PRIVATE_A_OCTET: u8 = 10;
const V4_LOOPBACK_OCTET: u8 = 127;
const V4_CGNAT_OCTET: u8 = 100;
const V4_CGNAT_SECOND_FROM: u8 = 64;
const V4_CGNAT_SECOND_TO: u8 = 127;
const V4_LINK_LOCAL_OCTET: u8 = 169;
const V4_LINK_LOCAL_SECOND: u8 = 254;
const V4_PRIVATE_B_OCTET: u8 = 172;
const V4_PRIVATE_B_SECOND_FROM: u8 = 16;
const V4_PRIVATE_B_SECOND_TO: u8 = 31;
const V4_PRIVATE_C_OCTET: u8 = 192;
const V4_PRIVATE_C_SECOND: u8 = 168;
const V4_MULTICAST_FROM_OCTET: u8 = 224;

const V6_UNIQUE_LOCAL_FROM: u16 = 0xfc00;
const V6_UNIQUE_LOCAL_TO: u16 = 0xfdff;
const V6_LINK_LOCAL_FROM: u16 = 0xfe80;
const V6_LINK_LOCAL_TO: u16 = 0xfebf;
const V6_MULTICAST_FROM: u16 = 0xff00;

const HTTP_MOVED_PERMANENTLY: u16 = 301;
const HTTP_FOUND: u16 = 302;
const HTTP_SEE_OTHER: u16 = 303;
const HTTP_TEMPORARY_REDIRECT: u16 = 307;
const HTTP_PERMANENT_REDIRECT: u16 = 308;

/// Whether the process environment lifts private-address blocking for `web-fetch`.
#[must_use]
pub fn rc_web_fetch_allows_private_from_env(env: &BTreeMap<String, String>) -> bool {
    rc_web_fetch_allows_private_value(env.get(RC_WEB_FETCH_ALLOW_PRIVATE_ENV).map(String::as_str))
}

/// Whether an optional environment variable value enables private-address `web-fetch`.
#[must_use]
pub fn rc_web_fetch_allows_private_value(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Settled result of one `worker/web-fetch` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcWebFetchOutcome {
    Fetched {
        url: String,
        destination_url: String,
        content_type: Option<String>,
        text: String,
    },
    Refused {
        error_type: String,
        error_message: String,
    },
}

/// Single HTTP hop returned to the bounds checker with streaming body intact.
pub struct RcWebFetchHop {
    pub status: u16,
    pub location: Option<String>,
    pub content_type: Option<String>,
    pub body: BoxBody,
}

/// Async dialer callback used by [`fetch_through_web_proxy`].
pub type RcWebDialFn = Arc<
    dyn Fn(ParsedWebUrl) -> Pin<Box<dyn Future<Output = Result<RcWebFetchHop, String>> + Send>>
        + Send
        + Sync,
>;

/// Async DNS lookup callback returning all resolved IP strings for a hostname.
pub type RcWebLookupFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>
        + Send
        + Sync,
>;

/// Callable web-fetch implementation wired into [`crate::rc_self_host::RcSelfHostDeps`].
pub type RcWebFetcher =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = RcWebFetchOutcome> + Send>> + Send + Sync>;

/// Injected transport/DNS dependencies and bounds for [`fetch_through_web_proxy`].
pub struct RcWebFetchDeps {
    pub dial: RcWebDialFn,
    pub lookup: RcWebLookupFn,
    pub allow_private: bool,
    pub deadline_ms: u64,
}

fn refused(error_type: &str, error_message: String) -> RcWebFetchOutcome {
    RcWebFetchOutcome::Refused {
        error_type: format!("{ERROR_PREFIX}{error_type}"),
        error_message,
    }
}

fn is_private_v4(addr: Ipv4Addr) -> bool {
    let [first, second, ..] = addr.octets();
    if first == V4_THIS_NETWORK_OCTET || first == V4_PRIVATE_A_OCTET || first == V4_LOOPBACK_OCTET {
        return true;
    }
    if first == V4_CGNAT_OCTET && (V4_CGNAT_SECOND_FROM..=V4_CGNAT_SECOND_TO).contains(&second) {
        return true;
    }
    if first == V4_LINK_LOCAL_OCTET && second == V4_LINK_LOCAL_SECOND {
        return true;
    }
    if first == V4_PRIVATE_B_OCTET
        && (V4_PRIVATE_B_SECOND_FROM..=V4_PRIVATE_B_SECOND_TO).contains(&second)
    {
        return true;
    }
    if first == V4_PRIVATE_C_OCTET && second == V4_PRIVATE_C_SECOND {
        return true;
    }
    first >= V4_MULTICAST_FROM_OCTET
}

fn is_private_v6(addr: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = addr.to_ipv4_mapped() {
        return is_private_v4(mapped_v4);
    }
    if addr.is_unspecified() || addr.is_loopback() {
        return true;
    }
    let first_group = addr.segments()[0];
    if (V6_UNIQUE_LOCAL_FROM..=V6_UNIQUE_LOCAL_TO).contains(&first_group) {
        return true;
    }
    if (V6_LINK_LOCAL_FROM..=V6_LINK_LOCAL_TO).contains(&first_group) {
        return true;
    }
    first_group >= V6_MULTICAST_FROM
}

/// Returns `true` when `address` belongs to loopback, private interior, link-local, CGNAT,
/// unspecified, multicast, or reserved ranges — failing closed for unparseable strings.
#[must_use]
pub fn is_private_address(address: &str) -> bool {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => is_private_v4(v4),
        Ok(IpAddr::V6(v6)) => is_private_v6(v6),
        Err(_) => true,
    }
}

fn is_successful(status: u16) -> bool {
    (200..300).contains(&status)
}

fn is_redirect(status: u16) -> bool {
    matches!(
        status,
        HTTP_MOVED_PERMANENTLY
            | HTTP_FOUND
            | HTTP_SEE_OTHER
            | HTTP_TEMPORARY_REDIRECT
            | HTTP_PERMANENT_REDIRECT
    )
}

/// Returns `true` when `content_type` carries text/JSON/XML/script/YAML/CSV that safely decodes as UTF-8.
#[must_use]
pub fn readable_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let normalized = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let (main, sub) = match normalized.split_once('/') {
        Some((m, s)) => (m, s),
        None => (normalized.as_str(), ""),
    };
    if main == "text" {
        return true;
    }
    ["json", "xml", "javascript", "ecmascript", "yaml", "csv"]
        .iter()
        .any(|needle| sub.contains(needle))
}

enum ReadCappedOutcome {
    Text(String),
    TooLarge,
}

async fn read_capped(mut body: BoxBody) -> Result<ReadCappedOutcome, String> {
    let mut collected = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|err| err.to_string())?;
        if let Some(data) = frame.data_ref() {
            if collected.len().saturating_add(data.len()) > RC_WEB_FETCH_MAX_BYTES {
                return Ok(ReadCappedOutcome::TooLarge);
            }
            collected.extend_from_slice(data);
        }
    }
    Ok(ReadCappedOutcome::Text(
        String::from_utf8_lossy(&collected).into_owned(),
    ))
}

async fn check_target(url: &ParsedWebUrl, deps: &RcWebFetchDeps) -> Option<RcWebFetchOutcome> {
    if url.protocol != "http:" && url.protocol != "https:" {
        return Some(refused(
            "scheme",
            format!(
                "the web-fetch proxy dials http and https only, not {}",
                url.protocol
            ),
        ));
    }
    if deps.allow_private {
        return None;
    }
    let hostname = &url.dial_host;
    let addresses = if hostname.parse::<IpAddr>().is_ok() {
        vec![hostname.clone()]
    } else {
        match (deps.lookup)(hostname.clone()).await {
            Ok(addrs) if !addrs.is_empty() => addrs,
            Ok(_) | Err(_) => {
                return Some(refused("resolve", format!("{hostname} did not resolve")));
            }
        }
    };
    for address in &addresses {
        if is_private_address(address) {
            return Some(refused(
                "private_address",
                format!(
                    "{hostname} resolves to {address}, a private address this web-fetch proxy refuses; set {RC_WEB_FETCH_ALLOW_PRIVATE_ENV}=1 on the door if serving internal targets is intended"
                ),
            ));
        }
    }
    None
}

async fn fetch_loop(
    url: &str,
    mut current: ParsedWebUrl,
    deps: &RcWebFetchDeps,
) -> RcWebFetchOutcome {
    let mut redirects = 0usize;
    loop {
        if let Some(refusal) = check_target(&current, deps).await {
            return refusal;
        }
        let hop = match (deps.dial)(current.clone()).await {
            Ok(h) => h,
            Err(err) => {
                return refused(
                    "transport",
                    format!("the dial of {} failed: {err}", current.href),
                );
            }
        };
        if is_redirect(hop.status)
            && let Some(ref location) = hop.location
        {
            if redirects >= RC_WEB_FETCH_MAX_REDIRECTS {
                return refused(
                    "too_many_redirects",
                    format!(
                        "{url} followed more than {RC_WEB_FETCH_MAX_REDIRECTS} redirects without settling"
                    ),
                );
            }
            let Some(next) = resolve_web_url(&current.href, location) else {
                return refused(
                    "malformed_url",
                    format!(
                        "a redirect of {} named {location}, which is not a URL this proxy can dial",
                        current.href
                    ),
                );
            };
            match read_capped(hop.body).await {
                Ok(ReadCappedOutcome::TooLarge) => {
                    return refused(
                        "too_large",
                        format!(
                            "the body of a redirect from {url} exceeds the {RC_WEB_FETCH_MAX_BYTES} byte cap the CLI's proxy client reads"
                        ),
                    );
                }
                Ok(ReadCappedOutcome::Text(_)) => {}
                Err(err) => {
                    return refused(
                        "transport",
                        format!("the dial of {} failed: {err}", current.href),
                    );
                }
            }
            redirects += 1;
            current = next;
            continue;
        }
        if !is_successful(hop.status) {
            return refused(
                "status",
                format!(
                    "the target answered HTTP {} for {}",
                    hop.status, current.href
                ),
            );
        }
        let ct_display = hop.content_type.as_deref().unwrap_or("");
        if !readable_content_type(hop.content_type.as_deref()) {
            return refused(
                "content_type",
                format!(
                    "the target at {} served a {ct_display} answer, which the proxy's text field cannot carry",
                    current.href
                ),
            );
        }
        match read_capped(hop.body).await {
            Ok(ReadCappedOutcome::TooLarge) => {
                return refused(
                    "too_large",
                    format!(
                        "the body of {} exceeds the {RC_WEB_FETCH_MAX_BYTES} byte cap the CLI's proxy client reads",
                        current.href
                    ),
                );
            }
            Ok(ReadCappedOutcome::Text(text)) => {
                return RcWebFetchOutcome::Fetched {
                    url: url.to_owned(),
                    destination_url: current.href,
                    content_type: hop.content_type,
                    text,
                };
            }
            Err(err) => {
                return refused(
                    "transport",
                    format!("the dial of {} failed: {err}", current.href),
                );
            }
        }
    }
}

/// Executes one web-fetch proxy request enforcing URL validation, per-hop scheme and
/// private-address checks, redirect limits, readable content types, byte cap, and deadline.
pub async fn fetch_through_web_proxy(url: &str, deps: &RcWebFetchDeps) -> RcWebFetchOutcome {
    let Some(initial) = parse_web_url(url) else {
        return refused(
            "malformed_url",
            format!("{url} is not a URL this proxy can dial"),
        );
    };
    let budget = Duration::from_millis(deps.deadline_ms.max(1));
    match tokio::time::timeout(budget, fetch_loop(url, initial, deps)).await {
        Ok(outcome) => outcome,
        Err(_) => refused(
            "deadline",
            format!("the fetch of {url} did not settle within its deadline"),
        ),
    }
}

/// Builds the production [`RcWebFetcher`] backed by the door's exemption-safe [`PooledHttpClient`].
#[must_use]
pub fn real_rc_web_fetch(allow_private: bool, client: Arc<PooledHttpClient>) -> RcWebFetcher {
    let deps = Arc::new(RcWebFetchDeps {
        dial: Arc::new(move |url: ParsedWebUrl| {
            let client = Arc::clone(&client);
            Box::pin(async move {
                let target = if url.protocol == "https:" {
                    HttpTarget::https(&url.dial_host, url.effective_port)
                } else {
                    HttpTarget::http(&url.dial_host, url.effective_port)
                };
                let req = Request::builder()
                    .method(Method::GET)
                    .uri(url.path_and_query.as_str())
                    .header(header::ACCEPT, "*/*")
                    .header(header::ACCEPT_ENCODING, "identity")
                    .header(header::USER_AGENT, WEB_FETCH_USER_AGENT)
                    .body(empty_body())
                    .map_err(|err| err.to_string())?;
                let resp = client.send(&target, req).await.map_err(|e| e.to_string())?;
                let status = resp.status().as_u16();
                let location = resp
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let content_type = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok(RcWebFetchHop {
                    status,
                    location,
                    content_type,
                    body: resp.into_body(),
                })
            })
        }),
        lookup: Arc::new(|hostname: String| {
            Box::pin(async move {
                let addrs = tokio::net::lookup_host((hostname.as_str(), 0))
                    .await
                    .map_err(|err| err.to_string())?;
                let mut seen = BTreeSet::new();
                let mut out = Vec::new();
                for sock in addrs {
                    let ip = sock.ip().to_string();
                    if seen.insert(ip.clone()) {
                        out.push(ip);
                    }
                }
                Ok(out)
            })
        }),
        allow_private,
        deadline_ms: RC_WEB_FETCH_DEADLINE_MS,
    });
    Arc::new(move |url: String| {
        let deps = Arc::clone(&deps);
        Box::pin(async move { fetch_through_web_proxy(&url, &deps).await })
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent_shim_net::http_client::{full_body, segments_body};
    use bytes::Bytes;

    use super::*;

    fn ok_hop(status: u16, content_type: Option<&str>, text: &str) -> RcWebFetchHop {
        RcWebFetchHop {
            status,
            location: None,
            content_type: content_type.map(str::to_owned),
            body: full_body(Bytes::copy_from_slice(text.as_bytes())),
        }
    }

    fn redirect_hop(status: u16, location: &str, body_bytes: Vec<u8>) -> RcWebFetchHop {
        RcWebFetchHop {
            status,
            location: Some(location.to_owned()),
            content_type: Some("text/plain".to_owned()),
            body: full_body(Bytes::from(body_bytes)),
        }
    }

    #[test]
    fn private_address_blocks_loopback_private_cgnat_link_local_multicast_and_v4_mapped() {
        for priv_addr in [
            "0.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "127.12.34.56",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:7f00:1",
            "::ffff:169.254.169.254",
            "not-an-ip",
        ] {
            assert!(
                is_private_address(priv_addr),
                "expected private: {priv_addr}"
            );
        }

        for pub_addr in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.254",
            "100.128.0.1",
            "172.15.255.254",
            "172.32.0.1",
            "192.167.1.1",
            "223.255.255.254",
            "2606:4700:4700::1111",
            "::ffff:93.184.216.34",
        ] {
            assert!(!is_private_address(pub_addr), "expected public: {pub_addr}");
        }
    }

    #[test]
    fn readable_content_type_matches_ts_rules() {
        assert!(readable_content_type(None));
        assert!(readable_content_type(Some("   ")));
        assert!(readable_content_type(Some("text/html; charset=utf-8")));
        assert!(readable_content_type(Some("application/json")));
        assert!(readable_content_type(Some("application/problem+json")));
        assert!(readable_content_type(Some("application/javascript")));
        assert!(readable_content_type(Some("application/x-yaml")));
        assert!(!readable_content_type(Some("image/png")));
        assert!(!readable_content_type(Some("application/octet-stream")));
    }

    #[tokio::test]
    async fn blocks_private_literal_and_redirect_ssrf_unless_allow_private() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_dial = Arc::clone(&calls);
        let deps = RcWebFetchDeps {
            dial: Arc::new(move |url| {
                let n = calls_dial.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 && url.dial_host == "public.example" {
                        Ok(redirect_hop(
                            302,
                            "http://127.0.0.1:8080/secret",
                            b"bye".to_vec(),
                        ))
                    } else {
                        Ok(ok_hop(200, Some("text/plain"), "secret"))
                    }
                })
            }),
            lookup: Arc::new(|host| {
                Box::pin(async move {
                    if host == "public.example" {
                        Ok(vec!["93.184.216.34".to_owned()])
                    } else {
                        Err("nxdomain".to_owned())
                    }
                })
            }),
            allow_private: false,
            deadline_ms: 5_000,
        };

        // Direct v4-mapped IPv6 literal never dials.
        let direct = fetch_through_web_proxy("http://[::ffff:7f00:1]/x", &deps).await;
        assert!(matches!(
            direct,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_private_address"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Redirect from public host to loopback stops before dialing second hop.
        let redir = fetch_through_web_proxy("https://public.example/start", &deps).await;
        assert!(matches!(
            redir,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_private_address"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Non-http scheme refused.
        let scheme = fetch_through_web_proxy("file:///etc/passwd", &deps).await;
        assert!(matches!(
            scheme,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_scheme"
        ));

        // Lifting private stance allows the redirect target.
        let allow_deps = RcWebFetchDeps {
            allow_private: true,
            dial: Arc::clone(&deps.dial),
            lookup: Arc::clone(&deps.lookup),
            deadline_ms: 5_000,
        };
        calls.store(0, Ordering::SeqCst);
        let allowed = fetch_through_web_proxy("https://public.example/start", &allow_deps).await;
        assert_eq!(
            allowed,
            RcWebFetchOutcome::Fetched {
                url: "https://public.example/start".to_owned(),
                destination_url: "http://127.0.0.1:8080/secret".to_owned(),
                content_type: Some("text/plain".to_owned()),
                text: "secret".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn enforces_redirect_cap_content_type_status_size_cap_and_deadline() {
        let hop_count = Arc::new(AtomicUsize::new(0));
        let hc = Arc::clone(&hop_count);
        let endless_redirect_deps = RcWebFetchDeps {
            dial: Arc::new(move |_| {
                let i = hc.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move { Ok(redirect_hop(301, &format!("/step/{i}"), Vec::new())) })
            }),
            lookup: Arc::new(|_| Box::pin(async { Ok(vec!["93.184.216.34".to_owned()]) })),
            allow_private: false,
            deadline_ms: 5_000,
        };
        let too_many =
            fetch_through_web_proxy("https://example.com/step/0", &endless_redirect_deps).await;
        assert!(matches!(
            too_many,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_too_many_redirects"
        ));

        let binary_deps = RcWebFetchDeps {
            dial: Arc::new(|_| Box::pin(async { Ok(ok_hop(200, Some("image/png"), "pngdata")) })),
            lookup: Arc::new(|_| Box::pin(async { Ok(vec!["93.184.216.34".to_owned()]) })),
            allow_private: false,
            deadline_ms: 5_000,
        };
        let binary = fetch_through_web_proxy("https://example.com/pic.png", &binary_deps).await;
        assert!(matches!(
            binary,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_content_type"
        ));

        let err_status_deps = RcWebFetchDeps {
            dial: Arc::new(|_| Box::pin(async { Ok(ok_hop(404, Some("text/plain"), "nope")) })),
            lookup: Arc::new(|_| Box::pin(async { Ok(vec!["93.184.216.34".to_owned()]) })),
            allow_private: false,
            deadline_ms: 5_000,
        };
        let status_fail =
            fetch_through_web_proxy("https://example.com/missing", &err_status_deps).await;
        assert!(matches!(
            status_fail,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_status"
        ));

        let oversized_deps = RcWebFetchDeps {
            dial: Arc::new(|_| {
                Box::pin(async {
                    let big = Bytes::from(vec![b'a'; RC_WEB_FETCH_MAX_BYTES + 1]);
                    Ok(RcWebFetchHop {
                        status: 200,
                        location: None,
                        content_type: Some("text/plain".to_owned()),
                        body: segments_body(vec![
                            big.slice(..RC_WEB_FETCH_MAX_BYTES),
                            big.slice(RC_WEB_FETCH_MAX_BYTES..),
                        ]),
                    })
                })
            }),
            lookup: Arc::new(|_| Box::pin(async { Ok(vec!["93.184.216.34".to_owned()]) })),
            allow_private: false,
            deadline_ms: 5_000,
        };
        let too_large = fetch_through_web_proxy("https://example.com/huge", &oversized_deps).await;
        assert!(matches!(
            too_large,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_too_large"
        ));

        let slow_deps = RcWebFetchDeps {
            dial: Arc::new(|_| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(ok_hop(200, Some("text/plain"), "late"))
                })
            }),
            lookup: Arc::new(|_| Box::pin(async { Ok(vec!["93.184.216.34".to_owned()]) })),
            allow_private: false,
            deadline_ms: 15,
        };
        let timed_out = fetch_through_web_proxy("https://example.com/slow", &slow_deps).await;
        assert!(matches!(
            timed_out,
            RcWebFetchOutcome::Refused { ref error_type, .. } if error_type == "web_fetch_deadline"
        ));
    }
}
