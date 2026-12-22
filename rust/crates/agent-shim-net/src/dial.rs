//! Reserved source-port rotation, bind/connect failure classification, and
//! outbound TCP/TLS dialer matching `src/frontdoor/doorDial.ts` and `connectEffects.ts`.

use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use rustls::pki_types::ServerName;
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::client::TlsStream;

use crate::dns::DoorLookup;
use crate::error::NetError;
use crate::tls::{TlsClientOptions, tls_connector};

/// First port of the door's reserved source-port range (below IANA ephemeral ports `49152+`).
pub const DOOR_SOURCE_PORT_START: u16 = 47_900;
/// Number of ports in the door's reserved source-port range.
pub const DOOR_SOURCE_PORT_COUNT: usize = 1000;
/// Last inclusive port of the door's reserved source-port range (`48899`).
pub const DOOR_SOURCE_PORT_END: u16 = DOOR_SOURCE_PORT_START + (DOOR_SOURCE_PORT_COUNT as u16) - 1;

/// Why a reserved source port could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourcePortFailure {
    /// Another socket temporarily holds the port (`EADDRINUSE` / `EADDRNOTAVAIL`).
    Held,
    /// Windows excluded-port range refused `bind` with `EACCES` / `WSAEACCES` (`10013`).
    Excluded,
}

/// Which socket syscall failed during a dial attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialSyscall {
    Bind,
    Connect,
}

/// Structured record of a single socket dial failure used by classification and rotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptFailure {
    pub syscall: DialSyscall,
    pub kind: ErrorKind,
    pub raw_os_error: Option<i32>,
    pub message: String,
    /// The error code Node names a connect failure by, when the failure is one it names.
    pub code: Option<&'static str>,
}

/// The code Node reports for a connect failure of `kind`, which the reasons of a failed dial lead with.
#[must_use]
pub const fn node_error_code(kind: ErrorKind) -> Option<&'static str> {
    match kind {
        ErrorKind::ConnectionRefused => Some("ECONNREFUSED"),
        ErrorKind::ConnectionReset => Some("ECONNRESET"),
        ErrorKind::TimedOut => Some("ETIMEDOUT"),
        ErrorKind::NetworkUnreachable => Some("ENETUNREACH"),
        ErrorKind::HostUnreachable => Some("EHOSTUNREACH"),
        ErrorKind::AddrNotAvailable => Some("EADDRNOTAVAIL"),
        ErrorKind::AddrInUse => Some("EADDRINUSE"),
        ErrorKind::PermissionDenied => Some("EACCES"),
        _ => None,
    }
}

/// A failed connect to `remote` as Node words it (`connect ECONNREFUSED 127.0.0.1:1`, the local end left out), or the operating system's own words for a failure Node has no code for.
#[must_use]
pub fn connect_failure(err: &io::Error, remote: SocketAddr) -> NetError {
    match node_error_code(err.kind()) {
        Some(code) => NetError::Connect {
            code,
            message: format!("connect {code} {}:{}", remote.ip(), remote.port()),
        },
        None => NetError::Dial(err.to_string()),
    }
}

impl AttemptFailure {
    /// Constructs an [`AttemptFailure`] from a `std::io::Error` and syscall stage.
    #[must_use]
    pub fn from_io(syscall: DialSyscall, err: &io::Error) -> Self {
        Self {
            syscall,
            kind: err.kind(),
            raw_os_error: err.raw_os_error(),
            message: err.to_string(),
            code: None,
        }
    }

    /// Constructs an [`AttemptFailure`] from a failed connect to `remote`, worded as Node words it.
    #[must_use]
    pub fn from_connect(err: &io::Error, remote: SocketAddr) -> Self {
        let message = connect_failure(err, remote).to_string();
        Self {
            syscall: DialSyscall::Connect,
            kind: err.kind(),
            raw_os_error: err.raw_os_error(),
            message,
            code: node_error_code(err.kind()),
        }
    }
}

#[cfg(windows)]
fn is_windows_excluded_error(failure: &AttemptFailure) -> bool {
    failure.raw_os_error == Some(10_013)
        || failure.kind == ErrorKind::PermissionDenied
        || failure
            .raw_os_error
            .is_some_and(agent_shim_win::net::is_excluded_port_error_code)
}

#[cfg(not(windows))]
fn is_windows_excluded_error(failure: &AttemptFailure) -> bool {
    failure.raw_os_error == Some(10_013) || failure.kind == ErrorKind::PermissionDenied
}

/// Classifies one dial failure matching `sourcePortClassifier` in `src/frontdoor/doorDial.ts`.
#[must_use]
pub fn classify_source_port_failure(
    is_windows: bool,
    failure: &AttemptFailure,
) -> Option<SourcePortFailure> {
    if matches!(
        failure.kind,
        ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable
    ) {
        return Some(SourcePortFailure::Held);
    }
    if is_windows && failure.syscall == DialSyscall::Bind && is_windows_excluded_error(failure) {
        return Some(SourcePortFailure::Excluded);
    }
    None
}

/// Judges a multi-address dial aggregate by its constituent attempt failures:
/// any `Excluded` attempt makes the whole `Excluded`; otherwise any `Held` makes it `Held`.
#[must_use]
pub fn classify_aggregate_failure(
    is_windows: bool,
    failures: &[AttemptFailure],
) -> Option<SourcePortFailure> {
    let mut held = false;
    for failure in failures {
        match classify_source_port_failure(is_windows, failure) {
            Some(SourcePortFailure::Excluded) => return Some(SourcePortFailure::Excluded),
            Some(SourcePortFailure::Held) => held = true,
            None => {}
        }
    }
    held.then_some(SourcePortFailure::Held)
}

#[derive(Debug)]
struct RangeState {
    next: u16,
    excluded: BTreeSet<u16>,
}

/// Rotating, thread-safe allocator over an inclusive range of local source ports (`SourcePortRange`),
/// tracking OS-excluded ports and clearing exclusions only after one full pass finds nothing usable.
#[derive(Debug)]
pub struct SourcePortRange {
    start: u16,
    end: u16,
    count: usize,
    state: Mutex<RangeState>,
}

impl SourcePortRange {
    /// Creates a rotation starting at `start` over `start..=end`.
    #[must_use]
    pub fn new(start: u16, end: u16) -> Self {
        Self::with_first(start, end, start)
    }

    /// Creates a rotation over `start..=end` whose first handed-out port is `first`.
    ///
    /// # Panics
    ///
    /// Panics if `end < start` or `first` lies outside `start..=end`.
    #[must_use]
    pub fn with_first(start: u16, end: u16, first: u16) -> Self {
        assert!(end >= start, "source port range end must be >= start");
        assert!(
            first >= start && first <= end,
            "first source port must fall inside {start}..={end}"
        );
        Self {
            start,
            end,
            count: usize::from(end - start) + 1,
            state: Mutex::new(RangeState {
                next: first,
                excluded: BTreeSet::new(),
            }),
        }
    }

    /// Returns the production door source-port rotation (`47900..=48899`).
    #[must_use]
    pub fn default_door_range() -> Self {
        Self::new(DOOR_SOURCE_PORT_START, DOOR_SOURCE_PORT_END)
    }

    #[must_use]
    pub const fn start(&self) -> u16 {
        self.start
    }

    #[must_use]
    pub const fn end(&self) -> u16 {
        self.end
    }

    #[must_use]
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Returns the next non-excluded port in rotation, wrapping across `start..=end`.
    /// If every port has been excluded, resets exclusions and returns the next port.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn take(&self) -> u16 {
        let mut guard = self.state.lock().expect("source port mutex poisoned");
        for _ in 0..self.count {
            let port = guard.next;
            guard.next = if port == self.end {
                self.start
            } else {
                port + 1
            };
            if !guard.excluded.contains(&port) {
                return port;
            }
        }
        guard.excluded.clear();
        let port = guard.next;
        guard.next = if port == self.end {
            self.start
        } else {
            port + 1
        };
        port
    }

    /// Records `port` as excluded by the host OS so later dials skip it until a full cycle resets.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn exclude(&self, port: u16) {
        let mut guard = self.state.lock().expect("source port mutex poisoned");
        guard.excluded.insert(port);
    }
}

fn format_excluded_range_error(ports: &SourcePortRange, refused_count: usize) -> NetError {
    let scope = if refused_count == ports.count() {
        "every source port".to_owned()
    } else {
        format!(
            "{refused_count} of its {} source ports (the rest were held by other sockets)",
            ports.count()
        )
    };
    NetError::Dial(format!(
        "{scope} of the door's reserved range ({} to {}) could not be bound: Windows refuses a port inside an excluded range with EACCES (Hyper-V, WSL2 and Docker Desktop reserve blocks of ports). List the excluded ranges with `netsh int ipv4 show excludedportrange protocol=tcp`",
        ports.start(),
        ports.end()
    ))
}

fn summarize_failures(failures: &[AttemptFailure]) -> NetError {
    let msg = failures
        .iter()
        .map(|f| f.message.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    if msg.is_empty() {
        return NetError::Dial("connection failed".to_owned());
    }
    match failures.iter().find_map(|failure| failure.code) {
        Some(code) => NetError::Connect { code, message: msg },
        None => NetError::Dial(msg),
    }
}

/// Generic retry loop backing [`DoorDialer::dial_tcp`] and deterministic tests.
///
/// # Errors
///
/// Returns [`NetError::Dial`] matching `doorDial` failure and exclusion reporting.
pub async fn dial_with_attempts<S, F, Fut>(
    ports: &SourcePortRange,
    is_windows: bool,
    mut try_port: F,
) -> Result<S, NetError>
where
    F: FnMut(u16) -> Fut,
    Fut: std::future::Future<Output = Result<S, Vec<AttemptFailure>>>,
{
    let mut refused_so_far = 0usize;
    let total = ports.count();
    for attempt in 0..total {
        let port = ports.take();
        match try_port(port).await {
            Ok(sock) => return Ok(sock),
            Err(failures) => {
                let kind = classify_aggregate_failure(is_windows, &failures);
                let Some(kind) = kind else {
                    return Err(summarize_failures(&failures));
                };
                if kind == SourcePortFailure::Excluded {
                    ports.exclude(port);
                    refused_so_far += 1;
                }
                if attempt + 1 >= total {
                    if refused_so_far > 0 {
                        return Err(format_excluded_range_error(ports, refused_so_far));
                    }
                    return Err(summarize_failures(&failures));
                }
            }
        }
    }
    Err(NetError::Dial("source port range exhausted".to_owned()))
}

/// TLS options passed to [`DoorDialer::dial_tls`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsDialOptions {
    pub servername: Option<String>,
    pub alpn_protocols: Vec<Vec<u8>>,
    pub extra_ca_pems: Vec<String>,
    pub ca_only: bool,
    pub reject_unauthorized: bool,
}

impl Default for TlsDialOptions {
    fn default() -> Self {
        Self {
            servername: None,
            alpn_protocols: Vec::new(),
            extra_ca_pems: Vec::new(),
            ca_only: false,
            reject_unauthorized: true,
        }
    }
}

/// Outbound interception-proof dialer: IP literals dial from ephemeral ports; hostnames resolve
/// via direct RFC 1035 DNS (`DoorLookup`) and bind inside the pf-exempt `SourcePortRange`.
#[derive(Clone, Debug)]
pub struct DoorDialer {
    ports: Arc<SourcePortRange>,
    lookup: Arc<DoorLookup>,
    is_windows: bool,
}

impl DoorDialer {
    /// Creates a [`DoorDialer`] using `ports` and `lookup` with host OS platform detection.
    #[must_use]
    pub fn new(ports: Arc<SourcePortRange>, lookup: Arc<DoorLookup>) -> Self {
        Self {
            ports,
            lookup,
            is_windows: cfg!(windows),
        }
    }

    /// Overrides the platform flag (used for cross-platform failure classification tests).
    #[must_use]
    pub const fn with_is_windows(mut self, is_windows: bool) -> Self {
        self.is_windows = is_windows;
        self
    }

    #[must_use]
    pub fn lookup(&self) -> &Arc<DoorLookup> {
        &self.lookup
    }

    #[must_use]
    pub fn ports(&self) -> &Arc<SourcePortRange> {
        &self.ports
    }

    async fn connect_from_local_port(
        addrs: &[IpAddr],
        remote_port: u16,
        local_port: u16,
    ) -> Result<TcpStream, Vec<AttemptFailure>> {
        let mut failures = Vec::new();
        for &ip in addrs {
            let remote = SocketAddr::new(ip, remote_port);
            let local = match ip {
                IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), local_port),
                IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), local_port),
            };
            let socket = match ip {
                IpAddr::V4(_) => TcpSocket::new_v4(),
                IpAddr::V6(_) => TcpSocket::new_v6(),
            };
            let socket = match socket {
                Ok(s) => s,
                Err(err) => {
                    failures.push(AttemptFailure::from_io(DialSyscall::Bind, &err));
                    continue;
                }
            };
            let _ = socket.set_reuseaddr(true);
            if let Err(err) = socket.bind(local) {
                failures.push(AttemptFailure::from_io(DialSyscall::Bind, &err));
                continue;
            }
            match socket.connect(remote).await {
                Ok(stream) => return Ok(stream),
                Err(err) => {
                    failures.push(AttemptFailure::from_connect(&err, remote));
                }
            }
        }
        Err(failures)
    }

    /// Opens an outbound TCP stream to `host:port`, binding a reserved source port for hostnames
    /// (resolved via [`DoorLookup`]) or an ephemeral port for literal IP addresses.
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Dns`] on name resolution failure or [`NetError::Dial`] on connect failure.
    pub async fn dial_tcp(&self, host: &str, port: u16) -> Result<TcpStream, NetError> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            let remote = SocketAddr::new(ip, port);
            let stream = TcpStream::connect(remote)
                .await
                .map_err(|err| connect_failure(&err, remote))?;
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
        let addrs = self
            .lookup
            .resolve(host)
            .await
            .map_err(|err| NetError::Dns(err.to_string()))?;
        let stream = dial_with_attempts(&self.ports, self.is_windows, |local_port| {
            let addrs = addrs.clone();
            async move { Self::connect_from_local_port(&addrs, port, local_port).await }
        })
        .await?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    /// Opens a plain TCP connection without pinning a reserved source port (used for blind
    /// CONNECT tunnels where no exemption source port is required).
    ///
    /// # Errors
    ///
    /// Returns [`NetError::Dns`] or [`NetError::Dial`] if resolution or connect fails.
    pub async fn dial_tcp_ephemeral(&self, host: &str, port: u16) -> Result<TcpStream, NetError> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            let stream = TcpStream::connect(SocketAddr::new(ip, port))
                .await
                .map_err(|err| NetError::Dial(err.to_string()))?;
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
        let addrs = self
            .lookup
            .resolve(host)
            .await
            .map_err(|err| NetError::Dns(err.to_string()))?;
        let mut last_err = None;
        for ip in addrs {
            match TcpStream::connect(SocketAddr::new(ip, port)).await {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        Err(NetError::Dial(last_err.unwrap_or_else(|| {
            format!("unable to connect to {host}:{port}")
        })))
    }

    /// Dials `host:port` over [`Self::dial_tcp`] and wraps the stream in a `rustls` TLS session.
    ///
    /// # Errors
    ///
    /// Returns [`NetError`] if DNS resolution, TCP connect, TLS config, or handshake fails.
    pub async fn dial_tls(
        &self,
        host: &str,
        port: u16,
        opts: &TlsDialOptions,
    ) -> Result<TlsStream<TcpStream>, NetError> {
        let tcp = self.dial_tcp(host, port).await?;
        let connector = tls_connector(&TlsClientOptions {
            extra_ca_pems: opts.extra_ca_pems.clone(),
            ca_only: opts.ca_only,
            alpn_protocols: opts.alpn_protocols.clone(),
            danger_accept_invalid_certs: !opts.reject_unauthorized,
        })?;
        let sni_host = opts.servername.as_deref().unwrap_or(host).to_owned();
        let server_name = ServerName::try_from(sni_host)
            .map_err(|err| NetError::Tls(format!("invalid TLS server name: {err}")))?;
        connector
            .connect(server_name, tcp)
            .await
            .map_err(|err| NetError::Tls(format!("TLS handshake failed: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::server_config_for_leaf;
    use crate::x509::{generate_ca, mint_leaf, now_unix_secs};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    fn fail(spec: &str) -> AttemptFailure {
        let (code, sys) = spec.split_once('@').unwrap_or((spec, ""));
        let syscall = if sys == "bind" {
            DialSyscall::Bind
        } else {
            DialSyscall::Connect
        };
        let (kind, raw) = match code {
            "EADDRINUSE" => (ErrorKind::AddrInUse, None),
            "EADDRNOTAVAIL" => (ErrorKind::AddrNotAvailable, None),
            "EACCES" => (
                ErrorKind::PermissionDenied,
                if sys == "bind" { Some(10_013) } else { None },
            ),
            "ECONNREFUSED" => (ErrorKind::ConnectionRefused, None),
            _ => (ErrorKind::Other, None),
        };
        AttemptFailure {
            syscall,
            kind,
            raw_os_error: raw,
            message: spec.to_owned(),
            code: None,
        }
    }

    #[test]
    fn a_refused_connect_is_worded_as_node_words_it() {
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1);
        let refused = io::Error::from(ErrorKind::ConnectionRefused);
        let failure = connect_failure(&refused, remote);
        assert_eq!(failure.to_string(), "connect ECONNREFUSED 127.0.0.1:1");
        assert_eq!(
            failure.probe_reason(),
            "ECONNREFUSED: connect ECONNREFUSED 127.0.0.1:1"
        );
        let unnamed = connect_failure(&io::Error::from(ErrorKind::Other), remote);
        assert_eq!(unnamed.probe_reason(), unnamed.to_string());
        let attempt = AttemptFailure::from_connect(&refused, remote);
        assert_eq!(
            summarize_failures(&[attempt]).probe_reason(),
            failure.probe_reason()
        );
    }

    #[test]
    fn source_port_classifier_matches_platform_and_aggregate_rules() {
        assert_eq!(
            classify_source_port_failure(true, &fail("EADDRINUSE@bind")),
            Some(SourcePortFailure::Held)
        );
        assert_eq!(
            classify_source_port_failure(true, &fail("EADDRNOTAVAIL@connect")),
            Some(SourcePortFailure::Held)
        );
        assert_eq!(
            classify_source_port_failure(true, &fail("EACCES@bind")),
            Some(SourcePortFailure::Excluded)
        );
        assert_eq!(
            classify_source_port_failure(true, &fail("EACCES@connect")),
            None
        );
        assert_eq!(
            classify_source_port_failure(false, &fail("EACCES@bind")),
            None
        );
        assert_eq!(
            classify_aggregate_failure(true, &[fail("ECONNREFUSED@connect"), fail("EACCES@bind")]),
            Some(SourcePortFailure::Excluded)
        );
        assert_eq!(
            classify_aggregate_failure(
                false,
                &[fail("ECONNREFUSED@connect"), fail("EADDRINUSE@bind")]
            ),
            Some(SourcePortFailure::Held)
        );
        assert_eq!(
            classify_aggregate_failure(false, &[fail("EACCES@bind"), fail("ECONNREFUSED@connect")]),
            None
        );
    }

    #[test]
    fn source_port_range_skips_excluded_and_resets_after_full_cycle() {
        let range = SourcePortRange::with_first(10, 12, 11);
        assert_eq!(range.take(), 11);
        range.exclude(12);
        assert_eq!(range.take(), 10);
        range.exclude(10);
        range.exclude(11);
        // All 3 ports excluded -> cycle resets exclusions and resumes at next (`11`).
        assert_eq!(range.take(), 11);
        assert_eq!(range.take(), 12);
    }

    #[tokio::test]
    async fn dial_with_attempts_rotates_and_formats_excluded_range_messages() {
        // Moves past Windows excluded ports and connects on third port.
        let range = SourcePortRange::new(1, 3);
        let mut seen = Vec::new();
        let res = dial_with_attempts(&range, true, |port| {
            seen.push(port);
            let n = seen.len();
            async move {
                if n <= 2 {
                    Err(vec![fail("EACCES@bind")])
                } else {
                    Ok(port)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(res, 3);
        assert_eq!(seen, vec![1, 2, 3]);

        // Stops after one attempt per port when all excluded.
        let all_range = SourcePortRange::new(100, 102);
        let mut attempts = Vec::new();
        let err = dial_with_attempts(&all_range, true, |port| {
            attempts.push(port);
            async { Err::<(), _>(vec![fail("EACCES@bind")]) }
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, vec![100, 101, 102]);
        let msg = err.to_string();
        assert!(msg.contains("every source port of the door's reserved range (100 to 102)"));
        assert!(msg.contains("netsh int ipv4 show excludedportrange protocol=tcp"));

        // Mixed held + excluded reports partial count.
        let mix_range = SourcePortRange::new(100, 102);
        let mut step = 0usize;
        let mix_err = dial_with_attempts(&mix_range, true, |_| {
            step += 1;
            async move {
                if step < 3 {
                    Err::<(), _>(vec![fail("EADDRINUSE@bind")])
                } else {
                    Err(vec![fail("EACCES@bind")])
                }
            }
        })
        .await
        .unwrap_err();
        let mix_msg = mix_err.to_string();
        assert!(!mix_msg.contains("every source port"));
        assert!(mix_msg.contains("1 of its 3 source ports"));

        // Linux does NOT retry EACCES@bind.
        let linux_range = SourcePortRange::new(100, 102);
        let mut linux_seen = Vec::new();
        let linux_err = dial_with_attempts(&linux_range, false, |port| {
            linux_seen.push(port);
            async { Err::<(), _>(vec![fail("EACCES@bind")]) }
        })
        .await
        .unwrap_err();
        assert_eq!(linux_seen.len(), 1);
        assert!(linux_err.to_string().contains("EACCES@bind"));
    }

    #[tokio::test]
    async fn real_loopback_tcp_and_tls_dial_binds_reserved_source_port() {
        let base = 48_200 + u16::try_from(std::process::id() % 400).unwrap_or(0);
        let ports = Arc::new(SourcePortRange::new(base, base + 50));
        let lookup = Arc::new(DoorLookup::with_custom_resolver(|_| async {
            Ok(vec![Ipv4Addr::LOCALHOST])
        }));
        let dialer = DoorDialer::new(Arc::clone(&ports), lookup);

        let now = now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let leaf = mint_leaf(&ca, &["localhost"], now).unwrap();
        let acceptor =
            TlsAcceptor::from(server_config_for_leaf(&leaf, &[b"http/1.1".to_vec()]).unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer_port_tx, peer_port_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (sock, peer_addr) = listener.accept().await.unwrap();
            let _ = peer_port_tx.send(peer_addr.port());
            let mut tls = acceptor.accept(sock).await.unwrap();
            let mut buf = [0u8; 2];
            tls.read_exact(&mut buf).await.unwrap();
            tls.write_all(b"ok").await.unwrap();
            tls.shutdown().await.unwrap();
        });

        let mut tls_stream = dialer
            .dial_tls(
                "provider.example",
                addr.port(),
                &TlsDialOptions {
                    servername: Some("localhost".to_owned()),
                    alpn_protocols: vec![b"http/1.1".to_vec()],
                    extra_ca_pems: vec![ca.cert_pem],
                    ca_only: true,
                    reject_unauthorized: true,
                },
            )
            .await
            .unwrap();
        tls_stream.write_all(b"hi").await.unwrap();
        tls_stream.flush().await.unwrap();
        let mut reply = [0u8; 2];
        tls_stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ok");
        assert_eq!(
            tls_stream.get_ref().1.alpn_protocol(),
            Some(b"http/1.1".as_slice())
        );

        let observed_port = peer_port_rx.await.unwrap();
        assert!(observed_port >= base && observed_port <= base + 50);
    }
}
