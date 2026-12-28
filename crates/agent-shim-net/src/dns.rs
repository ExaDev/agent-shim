//! Direct RFC 1035 A-record DNS client bypassing `/etc/hosts` and mDNS, plus
//! `DoorLookup` (IP literal & RFC 6761 `localhost` shortcut) matching `src/frontdoor/doorDial.ts`.

use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

/// Hint appended to NXDOMAIN / NODATA errors so users understand why `/etc/hosts`,
/// `.local` (mDNS), or AAAA-only hosts are intentionally bypassed.
pub const DNS_BYPASS_HINT: &str = " (the door resolves names through DNS A records only, never the hosts file or mDNS and not AAAA records: give an IPv4 address for a host DNS does not list)";

const DNS_PORT: u16 = 53;
const DNS_HEADER_LEN: usize = 12;
const DNS_FLAG_QR: u16 = 0x8000;
const DNS_FLAG_TC: u16 = 0x0200;
const DNS_FLAG_RD: u16 = 0x0100;
const DNS_RCODE_MASK: u16 = 0x000f;
const DNS_RCODE_NXDOMAIN: u8 = 3;
const DNS_TYPE_A: u16 = 1;
const DNS_CLASS_IN: u16 = 1;
const MAX_LABEL_LEN: usize = 63;
const MAX_WIRE_NAME_LEN: usize = 255;
const MAX_POINTER_HOPS: usize = 32;
const MAX_UDP_PACKET: usize = 4096;

/// Errors raised during direct RFC 1035 A-record resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnsError {
    NotFound(String),
    NoData(String),
    ServerFailure { rcode: u8, host: String },
    Timeout(String),
    Io(String),
    InvalidName(String),
    MalformedResponse(String),
    NoNameservers,
}

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg) | Self::NoData(msg) => write!(f, "{msg}{DNS_BYPASS_HINT}"),
            Self::ServerFailure { rcode, host } => {
                write!(f, "DNS query for {host} failed with RCODE {rcode}")
            }
            Self::Timeout(host) => write!(f, "DNS query for {host} timed out"),
            Self::Io(msg) => write!(f, "DNS I/O error: {msg}"),
            Self::InvalidName(msg) => write!(f, "invalid DNS name: {msg}"),
            Self::MalformedResponse(msg) => write!(f, "malformed DNS response: {msg}"),
            Self::NoNameservers => write!(f, "no system DNS nameservers configured"),
        }
    }
}

impl std::error::Error for DnsError {}

impl DnsError {
    /// The code Node's error carries for this failure, which a probe's reason leads with: only the two absences have one here.
    #[must_use]
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::NotFound(_) => Some("ENOTFOUND"),
            Self::NoData(_) => Some("ENODATA"),
            _ => None,
        }
    }
}

/// Configuration for [`resolve_a_records`] and [`DoorLookup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsConfig {
    pub servers: Vec<SocketAddr>,
    pub timeout: Duration,
    pub attempts_per_server: usize,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            timeout: Duration::from_millis(2_500),
            attempts_per_server: 2,
        }
    }
}

impl DnsConfig {
    /// Discovers system DNS servers cleanly (`/etc/resolv.conf` on Unix,
    /// `iphlpapi::GetNetworkParams` on Windows).
    ///
    /// # Errors
    ///
    /// Returns [`DnsError::Io`] / [`DnsError::NoNameservers`] if no system resolvers are found.
    pub fn system() -> Result<Self, DnsError> {
        let servers = system_nameservers()?;
        if servers.is_empty() {
            return Err(DnsError::NoNameservers);
        }
        Ok(Self {
            servers,
            ..Self::default()
        })
    }
}

/// Parses `/etc/resolv.conf` content for `nameserver` IP entries.
#[must_use]
pub fn parse_resolv_conf(contents: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.split(['#', ';']).next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if keyword != "nameserver" {
            continue;
        }
        let Some(addr_str) = parts.next() else {
            continue;
        };
        // Strip optional zone suffix on link-local v6 entries if present.
        let clean = addr_str.split('%').next().unwrap_or(addr_str);
        if let Ok(ip) = clean.parse::<IpAddr>() {
            let sock = SocketAddr::new(ip, DNS_PORT);
            if !servers.contains(&sock) {
                servers.push(sock);
            }
        }
    }
    servers
}

#[cfg(unix)]
fn system_nameservers() -> Result<Vec<SocketAddr>, DnsError> {
    let text = std::fs::read_to_string("/etc/resolv.conf")
        .map_err(|err| DnsError::Io(format!("failed to read /etc/resolv.conf: {err}")))?;
    Ok(parse_resolv_conf(&text))
}

#[cfg(windows)]
fn system_nameservers() -> Result<Vec<SocketAddr>, DnsError> {
    let ips = agent_shim_win::net::system_dns_servers()
        .map_err(|err| DnsError::Io(format!("GetNetworkParams failed: {err}")))?;
    Ok(ips
        .into_iter()
        .map(|ip| SocketAddr::new(ip, DNS_PORT))
        .collect())
}

/// Encodes one RFC 1035 standard A/IN DNS query packet (`RD=1`).
///
/// # Errors
///
/// Returns [`DnsError::InvalidName`] if `host` is empty or violates label length limits.
pub fn encode_a_query(id: u16, host: &str) -> Result<Vec<u8>, DnsError> {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return Err(DnsError::InvalidName("empty hostname".to_owned()));
    }
    let mut qname = Vec::with_capacity(trimmed.len() + 2);
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > MAX_LABEL_LEN {
            return Err(DnsError::InvalidName(format!(
                "invalid DNS label length in {host}"
            )));
        }
        #[allow(clippy::cast_possible_truncation)]
        qname.push(label.len() as u8);
        qname.extend_from_slice(label.as_bytes());
    }
    qname.push(0);
    if qname.len() > MAX_WIRE_NAME_LEN {
        return Err(DnsError::InvalidName(format!(
            "DNS wire name exceeds 255 octets for {host}"
        )));
    }

    let mut packet = Vec::with_capacity(DNS_HEADER_LEN + qname.len() + 4);
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&DNS_FLAG_RD.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    packet.extend_from_slice(&qname);
    packet.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    packet.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    Ok(packet)
}

/// Decoded outcome of a single RFC 1035 DNS reply packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnsDecodedResponse {
    Truncated,
    Addresses(Vec<Ipv4Addr>),
}

fn read_u16(packet: &[u8], offset: usize) -> Result<u16, DnsError> {
    let hi = *packet
        .get(offset)
        .ok_or_else(|| DnsError::MalformedResponse("truncated packet".to_owned()))?;
    let lo = *packet
        .get(offset + 1)
        .ok_or_else(|| DnsError::MalformedResponse("truncated packet".to_owned()))?;
    Ok(u16::from_be_bytes([hi, lo]))
}

fn skip_dns_name(packet: &[u8], mut offset: usize) -> Result<usize, DnsError> {
    let mut hops = 0usize;
    let mut jumped = false;
    let mut next_after = 0usize;
    loop {
        let len = *packet
            .get(offset)
            .ok_or_else(|| DnsError::MalformedResponse("truncated DNS name".to_owned()))?;
        if len == 0 {
            if !jumped {
                return Ok(offset + 1);
            }
            return Ok(next_after);
        }
        if (len & 0xc0) == 0xc0 {
            hops += 1;
            if hops > MAX_POINTER_HOPS {
                return Err(DnsError::MalformedResponse(
                    "DNS name compression pointer loop".to_owned(),
                ));
            }
            let ptr = usize::from(read_u16(packet, offset)? & 0x3fff);
            if ptr >= packet.len() {
                return Err(DnsError::MalformedResponse(
                    "DNS name pointer out of bounds".to_owned(),
                ));
            }
            if !jumped {
                next_after = offset + 2;
                jumped = true;
            }
            offset = ptr;
        } else if (len & 0xc0) == 0 {
            let next = offset + 1 + usize::from(len);
            if next > packet.len() {
                return Err(DnsError::MalformedResponse(
                    "DNS label extends past packet".to_owned(),
                ));
            }
            offset = next;
        } else {
            return Err(DnsError::MalformedResponse(
                "invalid DNS label tag bits".to_owned(),
            ));
        }
    }
}

/// Parses an RFC 1035 DNS reply packet, returning [`DnsDecodedResponse::Truncated`] when TC=1
/// or the collected IPv4 A records when non-empty.
///
/// # Errors
///
/// Returns [`DnsError::MalformedResponse`], [`DnsError::NotFound`], [`DnsError::NoData`], or
/// [`DnsError::ServerFailure`] matching Node's `dns.resolve4` / `createDoorLookup` contract.
pub fn decode_a_response(
    packet: &[u8],
    expected_id: u16,
    host: &str,
) -> Result<DnsDecodedResponse, DnsError> {
    if packet.len() < DNS_HEADER_LEN {
        return Err(DnsError::MalformedResponse(
            "response shorter than 12-byte DNS header".to_owned(),
        ));
    }
    let id = read_u16(packet, 0)?;
    if id != expected_id {
        return Err(DnsError::MalformedResponse(format!(
            "mismatched DNS transaction id {id} != {expected_id}"
        )));
    }
    let flags = read_u16(packet, 2)?;
    if (flags & DNS_FLAG_QR) == 0 {
        return Err(DnsError::MalformedResponse(
            "DNS packet is a query, not a response".to_owned(),
        ));
    }
    if (flags & DNS_FLAG_TC) != 0 {
        return Ok(DnsDecodedResponse::Truncated);
    }
    #[allow(clippy::cast_possible_truncation)]
    let rcode = (flags & DNS_RCODE_MASK) as u8;
    if rcode == DNS_RCODE_NXDOMAIN {
        return Err(DnsError::NotFound(format!("queryA ENOTFOUND {host}")));
    }
    if rcode != 0 {
        return Err(DnsError::ServerFailure {
            rcode,
            host: host.to_owned(),
        });
    }

    let qdcount = usize::from(read_u16(packet, 4)?);
    let ancount = usize::from(read_u16(packet, 6)?);
    let mut offset = DNS_HEADER_LEN;
    for _ in 0..qdcount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 4 > packet.len() {
            return Err(DnsError::MalformedResponse(
                "truncated DNS question entry".to_owned(),
            ));
        }
        offset += 4;
    }

    let mut addrs = Vec::new();
    for _ in 0..ancount {
        offset = skip_dns_name(packet, offset)?;
        let rtype = read_u16(packet, offset)?;
        let rclass = read_u16(packet, offset + 2)?;
        // ttl = offset + 4..offset + 8
        let rdlength = usize::from(read_u16(packet, offset + 8)?);
        let rdata_start = offset + 10;
        let rdata_end = rdata_start
            .checked_add(rdlength)
            .ok_or_else(|| DnsError::MalformedResponse("rdlength overflow".to_owned()))?;
        if rdata_end > packet.len() {
            return Err(DnsError::MalformedResponse(
                "truncated DNS resource record".to_owned(),
            ));
        }
        if rtype == DNS_TYPE_A && rclass == DNS_CLASS_IN && rdlength == 4 {
            addrs.push(Ipv4Addr::new(
                packet[rdata_start],
                packet[rdata_start + 1],
                packet[rdata_start + 2],
                packet[rdata_start + 3],
            ));
        }
        offset = rdata_end;
    }
    if addrs.is_empty() {
        return Err(DnsError::NoData(format!("queryA ENODATA {host}")));
    }
    Ok(DnsDecodedResponse::Addresses(addrs))
}

fn random_tx_id() -> Result<u16, DnsError> {
    let mut buf = [0u8; 2];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| DnsError::Io("entropy failure generating DNS transaction id".to_owned()))?;
    Ok(u16::from_be_bytes(buf))
}

async fn query_server_tcp(
    server: SocketAddr,
    query: &[u8],
    tx_id: u16,
    host: &str,
    timeout: Duration,
) -> Result<Vec<Ipv4Addr>, DnsError> {
    let res = tokio::time::timeout(timeout, async {
        let mut stream = TcpStream::connect(server)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        let len_u16 = u16::try_from(query.len())
            .map_err(|_| DnsError::InvalidName("DNS query too large for TCP".to_owned()))?;
        stream
            .write_all(&len_u16.to_be_bytes())
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        stream
            .write_all(query)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        stream
            .flush()
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;

        let mut len_buf = [0u8; 2];
        stream
            .read_exact(&mut len_buf)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        let msg_len = usize::from(u16::from_be_bytes(len_buf));
        let mut resp = vec![0u8; msg_len];
        stream
            .read_exact(&mut resp)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        match decode_a_response(&resp, tx_id, host)? {
            DnsDecodedResponse::Addresses(addrs) => Ok(addrs),
            DnsDecodedResponse::Truncated => Err(DnsError::MalformedResponse(
                "TCP DNS response unexpectedly had TC=1".to_owned(),
            )),
        }
    })
    .await;
    res.unwrap_or_else(|_| Err(DnsError::Timeout(host.to_owned())))
}

async fn query_server_udp(
    server: SocketAddr,
    query: &[u8],
    tx_id: u16,
    host: &str,
    timeout: Duration,
) -> Result<Vec<Ipv4Addr>, DnsError> {
    let bind_addr: SocketAddr = match server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let res = tokio::time::timeout(timeout, async {
        let sock = UdpSocket::bind(bind_addr)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        sock.connect(server)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;
        sock.send(query)
            .await
            .map_err(|e| DnsError::Io(e.to_string()))?;

        let mut buf = vec![0u8; MAX_UDP_PACKET];
        loop {
            let n = sock
                .recv(&mut buf)
                .await
                .map_err(|e| DnsError::Io(e.to_string()))?;
            match decode_a_response(&buf[..n], tx_id, host) {
                Ok(DnsDecodedResponse::Addresses(addrs)) => return Ok(addrs),
                Ok(DnsDecodedResponse::Truncated) => {
                    return query_server_tcp(server, query, tx_id, host, timeout).await;
                }
                Err(DnsError::MalformedResponse(msg))
                    if msg.starts_with("mismatched DNS transaction id") =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    })
    .await;
    res.unwrap_or_else(|_| Err(DnsError::Timeout(host.to_owned())))
}

/// Resolves `host` via direct RFC 1035 DNS A queries against `config.servers` (with TCP fallback
/// on truncated UDP responses).
///
/// # Errors
///
/// Returns [`DnsError`] on invalid name, missing nameservers, NXDOMAIN/NODATA, timeout, or RCODE failure.
pub async fn resolve_a_records(host: &str, config: &DnsConfig) -> Result<Vec<Ipv4Addr>, DnsError> {
    if config.servers.is_empty() {
        return Err(DnsError::NoNameservers);
    }
    let tx_id = random_tx_id()?;
    let query = encode_a_query(tx_id, host)?;
    let attempts = config.attempts_per_server.max(1);
    let mut last_err = DnsError::NoNameservers;

    for &server in &config.servers {
        for _ in 0..attempts {
            match query_server_udp(server, &query, tx_id, host, config.timeout).await {
                Ok(addrs) => return Ok(addrs),
                Err(
                    err @ (DnsError::NotFound(_)
                    | DnsError::NoData(_)
                    | DnsError::ServerFailure { .. }),
                ) => {
                    return Err(err);
                }
                Err(err) => {
                    last_err = err;
                }
            }
        }
    }
    Err(last_err)
}

type ResolveARecordsFn = Arc<
    dyn Fn(&str) -> Pin<Box<dyn Future<Output = Result<Vec<Ipv4Addr>, DnsError>> + Send>>
        + Send
        + Sync,
>;

/// The door's name lookup (IP literal passthrough, RFC 6761 `localhost` shortcut, and
/// `/etc/hosts`-bypassing RFC 1035 A-record resolution for all other names).
#[derive(Clone)]
pub struct DoorLookup {
    resolve_v4: ResolveARecordsFn,
}

impl fmt::Debug for DoorLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DoorLookup").finish_non_exhaustive()
    }
}

impl DoorLookup {
    /// Creates a [`DoorLookup`] backed by an explicit [`DnsConfig`].
    #[must_use]
    pub fn with_config(config: DnsConfig) -> Self {
        let cfg = Arc::new(config);
        Self {
            resolve_v4: Arc::new(move |host: &str| {
                let host = host.to_owned();
                let cfg = Arc::clone(&cfg);
                Box::pin(async move { resolve_a_records(&host, &cfg).await })
            }),
        }
    }

    /// Creates a [`DoorLookup`] backed by system DNS servers (`resolv.conf` / `GetNetworkParams`).
    ///
    /// # Errors
    ///
    /// Returns [`DnsError`] if discovering system resolvers fails.
    pub fn system() -> Result<Self, DnsError> {
        Ok(Self::with_config(DnsConfig::system()?))
    }

    /// Creates a [`DoorLookup`] backed by a custom async resolver callback (primarily for tests).
    #[must_use]
    pub fn with_custom_resolver<F, Fut>(resolver: F) -> Self
    where
        F: Fn(&str) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Ipv4Addr>, DnsError>> + Send + 'static,
    {
        Self {
            resolve_v4: Arc::new(move |host: &str| Box::pin(resolver(host))),
        }
    }

    /// Resolves `host` for outbound dial, returning IP literals and RFC 6761 `.localhost`
    /// addresses without touching DNS, and all other names via direct DNS A-record queries.
    ///
    /// # Errors
    ///
    /// Returns [`DnsError`] if DNS lookup fails.
    pub async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, DnsError> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        let lowered_owned = host.to_ascii_lowercase();
        let lowered = lowered_owned.strip_suffix('.').unwrap_or(&lowered_owned);
        if lowered == "localhost" || lowered.ends_with(".localhost") {
            return Ok(vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ]);
        }
        let addrs = (self.resolve_v4)(host).await?;
        Ok(addrs.into_iter().map(IpAddr::V4).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn build_dns_response(
        query: &[u8],
        rcode: u8,
        truncated: bool,
        a_records: &[Ipv4Addr],
        cname_only: bool,
    ) -> Vec<u8> {
        let qname_end = {
            let mut idx = DNS_HEADER_LEN;
            while idx < query.len() && query[idx] != 0 {
                idx += 1 + usize::from(query[idx]);
            }
            idx + 1 + 4
        };
        let mut resp = Vec::new();
        resp.extend_from_slice(&query[0..2]); // same ID
        let mut flags = DNS_FLAG_QR | (u16::from(rcode) & DNS_RCODE_MASK);
        if truncated {
            flags |= DNS_FLAG_TC;
        }
        resp.extend_from_slice(&flags.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
        let ancount = if truncated {
            0
        } else if cname_only {
            1
        } else {
            a_records.len() + usize::from(cname_only)
        };
        resp.extend_from_slice(&(u16::try_from(ancount).unwrap()).to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&query[DNS_HEADER_LEN..qname_end]); // Question copy

        if truncated {
            return resp;
        }
        if cname_only {
            // Compressed pointer to offset 12 (0xC00C), TYPE=CNAME (5), IN, TTL=60, target "x"
            resp.extend_from_slice(&0xc00cu16.to_be_bytes());
            resp.extend_from_slice(&5u16.to_be_bytes());
            resp.extend_from_slice(&1u16.to_be_bytes());
            resp.extend_from_slice(&60u32.to_be_bytes());
            resp.extend_from_slice(&3u16.to_be_bytes());
            resp.extend_from_slice(&[1, b'x', 0]);
            return resp;
        }
        for ip in a_records {
            resp.extend_from_slice(&0xc00cu16.to_be_bytes()); // compressed pointer -> query name
            resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
            resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
            resp.extend_from_slice(&60u32.to_be_bytes());
            resp.extend_from_slice(&4u16.to_be_bytes());
            resp.extend_from_slice(&ip.octets());
        }
        resp
    }

    #[test]
    fn parse_resolv_conf_skips_comments_and_dedups() {
        let cfg = parse_resolv_conf(
            "\
# comment
search local
nameserver 1.1.1.1 ; inline comment
nameserver 1.1.1.1
nameserver 2001:4860:4860::8888
",
        );
        assert_eq!(
            cfg,
            vec![
                "1.1.1.1:53".parse::<SocketAddr>().unwrap(),
                "[2001:4860:4860::8888]:53".parse::<SocketAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn decode_a_response_handles_compression_nxdomain_nodata_and_servfail() {
        let query = encode_a_query(0x1234, "api.example.com").unwrap();
        let ok = build_dns_response(&query, 0, false, &[Ipv4Addr::new(93, 184, 216, 34)], false);
        assert_eq!(
            decode_a_response(&ok, 0x1234, "api.example.com"),
            Ok(DnsDecodedResponse::Addresses(vec![Ipv4Addr::new(
                93, 184, 216, 34
            )]))
        );

        let nx = build_dns_response(&query, 3, false, &[], false);
        let nx_err = decode_a_response(&nx, 0x1234, "api.example.com").unwrap_err();
        assert!(matches!(nx_err, DnsError::NotFound(_)));
        assert!(nx_err.to_string().contains(DNS_BYPASS_HINT));

        let nodata = build_dns_response(&query, 0, false, &[], true);
        let nodata_err = decode_a_response(&nodata, 0x1234, "api.example.com").unwrap_err();
        assert!(matches!(nodata_err, DnsError::NoData(_)));
        assert!(nodata_err.to_string().contains(DNS_BYPASS_HINT));
        assert_eq!(
            crate::error::NetError::from(nodata_err).probe_reason(),
            format!("ENODATA: queryA ENODATA api.example.com{DNS_BYPASS_HINT}")
        );
        assert_eq!(
            crate::error::NetError::from(nx_err).probe_reason(),
            format!("ENOTFOUND: queryA ENOTFOUND api.example.com{DNS_BYPASS_HINT}")
        );

        let servfail = build_dns_response(&query, 2, false, &[], false);
        let sf_err = decode_a_response(&servfail, 0x1234, "api.example.com").unwrap_err();
        assert!(matches!(sf_err, DnsError::ServerFailure { rcode: 2, .. }));
        assert!(!sf_err.to_string().contains(DNS_BYPASS_HINT));
    }

    #[tokio::test]
    async fn door_lookup_bypasses_dns_for_ip_and_localhost_and_falls_back_udp_to_tcp_on_tc() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let lookup = DoorLookup::with_custom_resolver(move |_host| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![Ipv4Addr::new(10, 20, 30, 40)]) }
        });

        assert_eq!(
            lookup.resolve("127.0.0.1").await.unwrap(),
            vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]
        );
        assert_eq!(
            lookup.resolve("LOCALHOST.").await.unwrap(),
            vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            ]
        );
        assert_eq!(
            lookup.resolve("sub.localhost").await.unwrap(),
            vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            ]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Mock UDP + TCP server sharing the same bound port on 127.0.0.1.
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        let tcp = TcpListener::bind(addr).await.unwrap();

        tokio::spawn(async move {
            let mut buf = vec![0u8; 512];
            let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
            let tc_reply = build_dns_response(&buf[..n], 0, true, &[], false);
            udp.send_to(&tc_reply, peer).await.unwrap();
        });
        tokio::spawn(async move {
            let (mut stream, _) = tcp.accept().await.unwrap();
            let mut len_buf = [0u8; 2];
            stream.read_exact(&mut len_buf).await.unwrap();
            let mut q = vec![0u8; usize::from(u16::from_be_bytes(len_buf))];
            stream.read_exact(&mut q).await.unwrap();
            let resp = build_dns_response(&q, 0, false, &[Ipv4Addr::new(203, 0, 113, 7)], false);
            let resp_len = u16::try_from(resp.len()).unwrap();
            stream.write_all(&resp_len.to_be_bytes()).await.unwrap();
            stream.write_all(&resp).await.unwrap();
        });

        let dns_lookup = DoorLookup::with_config(DnsConfig {
            servers: vec![addr],
            timeout: Duration::from_secs(2),
            attempts_per_server: 1,
        });
        assert_eq!(
            dns_lookup.resolve("api.anthropic.com").await.unwrap(),
            vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7))]
        );
    }
}
