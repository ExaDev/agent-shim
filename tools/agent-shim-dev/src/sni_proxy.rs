//! The RC interception rig's standalone SNI proxy: one TLS server that terminates every redirected host with its own leaf, minted from a CA this generates, and pipes each session to that host's real upstream, recording every chunk both ways. It preserves the proxy proven live on the reference rig (ExaDev/agent-shim#182), with these properties:
//!
//! - the CA is persisted (certificate and key) and reused across restarts, so a re-run of the rig does not invalidate the container's `NODE_EXTRA_CA_CERTS` or an already completed login;
//! - the upstream address is resolved at startup by asking the nameserver directly, never through `/etc/hosts`, whose entries pin these very hosts to 127.0.0.1;
//! - upstream dials leave from the door's source-port range, which the rig's redirect exempts, or they would be redirected straight back into this proxy. It listens on 127.0.0.1 only.
//!
//! The capture file this proxy writes can contain credential material: read it, then delete it; never commit it.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use agent_shim_net::dial::{DoorDialer, SourcePortRange, TlsDialOptions};
use agent_shim_net::dns::{DnsConfig, DoorLookup, resolve_a_records};
use agent_shim_net::tls::sni_tls_acceptor_with_default;
use agent_shim_net::x509::{CaMaterial, generate_ca, mint_leaf, now_unix_secs};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::capture::record::{Direction, Record};
use crate::js;

const HOME: &str = "/tmp/agent-shim-rc-capture";
/// The port the rig's iptables REDIRECT sends every local 443 connection to; `scripts/rc-interception-rig.sh` names the same port where it writes that rule.
const PROXY_PORT: u16 = 47472;
/// The four Anthropic hosts that share one address, so one redirect carries them all and each needs its own leaf to pass hostname verification. The first is the one a client that names no host is served.
const HOSTS: [&str; 4] = [
    "api.anthropic.com",
    "platform.claude.com",
    "bridge.claudeusercontent.com",
    "claude.ai",
];
/// Characters of each captured chunk echoed to the proxy log, so one frame's echo stays short; the capture file itself keeps every chunk whole.
const CONSOLE_EXCERPT_CAP: usize = 150;

/// Where one proxy keeps its files and how it reaches the real hosts.
pub struct Config {
    pub home: PathBuf,
    pub listen: u16,
    pub upstream: Ipv4Addr,
    pub upstream_port: u16,
    /// CA certificates trusted instead of the public roots, for a stand-in upstream.
    pub upstream_cas: Vec<String>,
}

fn write(path: &Path, content: &str, private: bool) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    options
        .open(path)
        .and_then(|mut file| file.write_all(content.as_bytes()))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// The persisted CA, or a new one written out when not both halves exist: a certificate without its key can sign nothing, so it counts as absent and is replaced.
fn load_or_generate_ca(home: &Path) -> Result<CaMaterial, String> {
    let directory = home.join("ca");
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let cert = directory.join("sni-ca.pem");
    let key = directory.join("sni-ca.key.pem");
    if cert.exists() && key.exists() {
        let read = |path: &Path| std::fs::read_to_string(path).map_err(|error| error.to_string());
        return Ok(CaMaterial {
            cert_pem: read(&cert)?,
            key_pem: read(&key)?,
        });
    }
    let ca = generate_ca(now_unix_secs()).map_err(|error| error.to_string())?;
    write(&cert, &ca.cert_pem, false)?;
    write(&key, &ca.key_pem, true)?;
    Ok(ca)
}

/// The capture file, appended to by every connection.
struct Capture {
    file: PathBuf,
    frames: Mutex<u64>,
}

impl Capture {
    /// Appends one chunk, whole, one socket read a record, and echoes text chunks to the proxy log. The order of the ids is the order of the lines.
    fn record(&self, conn: u64, dir: Direction, host: &str, bytes: &[u8]) {
        let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        *frames += 1;
        let record = Record {
            ts: js::now_iso(),
            id: *frames,
            conn,
            dir,
            host: host.to_owned(),
            bytes: bytes.to_vec(),
        };
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)
            .and_then(|mut file| writeln!(file, "{}", record.line()));
        if let Err(fault) = appended {
            eprintln!(
                "rc-sni-proxy: cannot append to {}: {fault}",
                self.file.display()
            );
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            println!(
                "[{} {host}] {}",
                dir.as_str(),
                js::prefix(text, CONSOLE_EXCERPT_CAP)
            );
        }
    }
}

async fn pump<R, W>(
    mut from: R,
    mut to: W,
    capture: &Capture,
    conn: u64,
    dir: Direction,
    host: &str,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = from.read(&mut buffer).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        capture.record(conn, dir, host, &buffer[..read]);
        to.write_all(&buffer[..read]).await?;
        // A TLS stream holds back records the socket did not take; without this the end of a large message waits for the next one.
        to.flush().await?;
    }
}

/// A running proxy: its listening address, and the task that serves it.
pub struct Proxy {
    pub address: SocketAddr,
    pub serving: tokio::task::JoinHandle<()>,
}

/// Loads or creates the CA under `config.home`, binds, and serves every connection.
pub async fn start(config: Config) -> Result<Proxy, String> {
    let logs = config.home.join("logs");
    std::fs::create_dir_all(&logs).map_err(|error| error.to_string())?;
    let ca = load_or_generate_ca(&config.home)?;
    let now = now_unix_secs();
    let leaves = HOSTS
        .iter()
        .map(|&host| {
            mint_leaf(&ca, &[host], now)
                .map(|leaf| (host.to_owned(), leaf))
                .map_err(|error| error.to_string())
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let acceptor =
        sni_tls_acceptor_with_default(leaves, HOSTS[0]).map_err(|error| error.to_string())?;
    let upstream = config.upstream;
    let lookup = DoorLookup::with_custom_resolver(move |_| async move { Ok(vec![upstream]) });
    let dialer = DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(lookup),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.listen))
        .await
        .map_err(|error| format!("cannot listen on 127.0.0.1:{}: {error}", config.listen))?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let capture = Arc::new(Capture {
        file: logs.join("frontdoor-capture.jsonl"),
        frames: Mutex::new(0),
    });
    let options = TlsDialOptions {
        ca_only: !config.upstream_cas.is_empty(),
        extra_ca_pems: config.upstream_cas,
        ..TlsDialOptions::default()
    };
    let upstream_port = config.upstream_port;
    let connections = AtomicU64::new(0);
    let serving = tokio::spawn(async move {
        loop {
            let client: TcpStream = match listener.accept().await {
                Ok((client, _)) => client,
                Err(fault) => {
                    eprintln!("rc-sni-proxy: accept failed: {fault}");
                    continue;
                }
            };
            let conn = connections.fetch_add(1, Ordering::Relaxed) + 1;
            let (acceptor, dialer, capture, options) = (
                acceptor.clone(),
                dialer.clone(),
                Arc::clone(&capture),
                options.clone(),
            );
            tokio::spawn(async move {
                let client = match acceptor.accept(client).await {
                    Ok(client) => client,
                    Err(fault) => return println!("client err: {fault}"),
                };
                let host = client
                    .get_ref()
                    .1
                    .server_name()
                    .unwrap_or(HOSTS[0])
                    .to_owned();
                println!("=== {host} connected (conn {conn}) ===");
                // Nothing of the client's is read until the upstream session exists, or the session would stall with its first flight already consumed.
                let server = match dialer.dial_tls(&host, upstream_port, &options).await {
                    Ok(server) => server,
                    Err(fault) => return println!("{host} upstream err: {fault}"),
                };
                println!("=== {host} upstream ready ===");
                let (client_read, client_write) = tokio::io::split(client);
                let (server_read, server_write) = tokio::io::split(server);
                // Either side ending ends the session, as a closed socket on either end closed the other.
                let ended = tokio::select! {
                    ended = pump(client_read, server_write, &capture, conn, Direction::ClientToServer, &host) => ended,
                    ended = pump(server_read, client_write, &capture, conn, Direction::ServerToClient, &host) => ended,
                };
                if let Err(fault) = ended {
                    println!("{host} err: {fault}");
                }
            });
        }
    });
    Ok(Proxy { address, serving })
}

async fn serve_real() -> Result<(), String> {
    let dns = DnsConfig::system().map_err(|error| error.to_string())?;
    let upstream = *resolve_a_records(HOSTS[0], &dns)
        .await
        .map_err(|error| error.to_string())?
        .first()
        .ok_or_else(|| format!("no address for {}", HOSTS[0]))?;
    let home = PathBuf::from(HOME);
    println!(
        "upstream address for {}: {upstream}; CA at {HOME}/ca/sni-ca.pem",
        HOSTS.join(", ")
    );
    let proxy = start(Config {
        home,
        listen: PROXY_PORT,
        upstream,
        upstream_port: 443,
        upstream_cas: Vec::new(),
    })
    .await?;
    println!(
        "SNI proxy on {}; capture at {HOME}/logs/frontdoor-capture.jsonl",
        proxy.address
    );
    proxy.serving.await.map_err(|error| error.to_string())
}

pub fn run(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: agent-shim-dev rc-sni-proxy");
        return ExitCode::from(2);
    }
    match crate::runtime().and_then(|runtime| runtime.block_on(serve_real())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(fault) => {
            eprintln!("rc-sni-proxy: {fault}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use agent_shim_net::tls::tls_acceptor_for_leaf;

    use super::*;
    use crate::capture::record::parse_capture;

    /// The bytes of the large echo: far more than one socket read or TLS record.
    const LARGE: usize = 4 * 1024 * 1024;

    /// A stand-in upstream on the loopback that echoes what it reads, with a leaf for every proxied host from a CA of its own.
    async fn upstream() -> (u16, String) {
        let ca = generate_ca(now_unix_secs()).unwrap();
        let leaf = mint_leaf(&ca, &HOSTS, now_unix_secs()).unwrap();
        let acceptor = tls_acceptor_for_leaf(&leaf, &[]).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let mut stream = acceptor.accept(stream).await.unwrap();
                    let from_range = (47900..=48899).contains(&peer.port());
                    let mut buffer = vec![0; 64 * 1024];
                    let mut greeted = false;
                    // The session ending without a TLS close is the client going away, which ends the echo.
                    while let Ok(read) = stream.read(&mut buffer).await {
                        if read == 0 {
                            break;
                        }
                        if !greeted {
                            let greeting = format!("range={from_range} ");
                            stream.write_all(greeting.as_bytes()).await.unwrap();
                            greeted = true;
                        }
                        stream.write_all(&buffer[..read]).await.unwrap();
                        stream.flush().await.unwrap();
                    }
                });
            }
        });
        (port, ca.cert_pem)
    }

    #[test]
    fn a_session_is_terminated_piped_upstream_from_the_exempt_range_and_recorded() {
        let home = std::env::temp_dir().join(format!("agent-shim-dev-sni-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        crate::runtime().unwrap().block_on(async {
            let (port, upstream_ca) = upstream().await;
            let config = || Config {
                home: home.clone(),
                listen: 0,
                upstream: Ipv4Addr::LOCALHOST,
                upstream_port: port,
                upstream_cas: vec![upstream_ca.clone()],
            };
            let proxy = start(config()).await.unwrap();
            let ca = std::fs::read_to_string(home.join("ca/sni-ca.pem")).unwrap();
            let lookup =
                DoorLookup::with_custom_resolver(|_| async { Ok(vec![Ipv4Addr::LOCALHOST]) });
            let client = DoorDialer::new(
                Arc::new(SourcePortRange::default_door_range()),
                Arc::new(lookup),
            );
            let trusting = TlsDialOptions {
                extra_ca_pems: vec![ca.clone()],
                ca_only: true,
                ..TlsDialOptions::default()
            };
            let mut session = client
                .dial_tls("claude.ai", proxy.address.port(), &trusting)
                .await
                .unwrap();
            session.write_all(b"hello").await.unwrap();
            session.flush().await.unwrap();
            let mut greeting = [0; 16];
            session.read_exact(&mut greeting).await.unwrap();
            assert_eq!(&greeting, b"range=true hello");
            // Several megabytes come back whole, read while they are still being sent.
            let large: Vec<u8> = (0..LARGE).map(|at| (at % 251) as u8).collect();
            let (mut reading, mut writing) = tokio::io::split(session);
            let sent = large.clone();
            let writer = tokio::spawn(async move {
                writing.write_all(&sent).await.unwrap();
                writing.flush().await.unwrap();
                writing
            });
            let mut echoed = vec![0; large.len()];
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                reading.read_exact(&mut echoed),
            )
            .await
            .expect("the echo stalled")
            .unwrap();
            assert!(echoed == large, "the echo differs");
            drop(writer.await.unwrap());
            // A host outside the set gets no certificate.
            assert!(
                client
                    .dial_tls("example.test", proxy.address.port(), &trusting)
                    .await
                    .is_err()
            );
            proxy.serving.abort();
            // A restart reuses the CA, so whatever trusted it still does.
            let again = start(config()).await.unwrap();
            assert_eq!(
                std::fs::read_to_string(home.join("ca/sni-ca.pem")).unwrap(),
                ca
            );
            again.serving.abort();
        });
        let records = parse_capture(
            &std::fs::read_to_string(home.join("logs/frontdoor-capture.jsonl")).unwrap(),
        )
        .unwrap();
        let chunks: Vec<(Direction, &str, &[u8])> = records
            .iter()
            .map(|r| (r.dir, r.host.as_str(), r.bytes.as_slice()))
            .collect();
        assert_eq!(
            chunks[0],
            (Direction::ClientToServer, "claude.ai", b"hello".as_slice())
        );
        let whole = |wanted: Direction| -> usize {
            chunks
                .iter()
                .filter(|&&(dir, _, _)| dir == wanted)
                .map(|&(_, _, bytes)| bytes.len())
                .sum()
        };
        assert_eq!(whole(Direction::ClientToServer), 5 + LARGE);
        assert_eq!(whole(Direction::ServerToClient), 16 + LARGE);
        std::fs::remove_dir_all(home).unwrap();
    }
}
