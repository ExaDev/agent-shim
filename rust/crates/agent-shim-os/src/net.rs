//! Low-level Unix socket bind/connect helpers (source-port pinning for the
//! interception-proof outbound dialer and reuseaddr TCP listeners).

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};

#[cfg(unix)]
use rustix::net::{
    AddressFamily, SocketType, bind, connect, listen, sockopt::set_socket_reuseaddr,
};

/// A stream socket that a child process does not inherit. Apple systems cannot ask for that as the socket is made, so there it is marked straight afterwards.
#[cfg(unix)]
fn stream_socket(family: AddressFamily) -> io::Result<std::os::fd::OwnedFd> {
    #[cfg(target_vendor = "apple")]
    {
        let fd = rustix::net::socket(family, SocketType::STREAM, None)?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        Ok(fd)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        use rustix::net::{SocketFlags, socket_with};
        Ok(socket_with(
            family,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?)
    }
}

/// Return `true` if `err` indicates a local source port is already bound or
/// excluded by the host kernel/firewall.
pub fn is_source_port_busy(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::AddrInUse
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::AddrNotAvailable
    )
}

/// Bind a blocking TCP stream to `local` with `SO_REUSEADDR` and connect to
/// `remote`.
#[cfg(unix)]
pub fn bind_and_connect(local: SocketAddr, remote: SocketAddr) -> io::Result<TcpStream> {
    let family = match remote {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    let fd = stream_socket(family)?;
    set_socket_reuseaddr(&fd, true).map_err(io::Error::from)?;
    bind(&fd, &local).map_err(io::Error::from)?;
    connect(&fd, &remote).map_err(io::Error::from)?;
    Ok(TcpStream::from(fd))
}

/// Connect to `remote` binding a specific local `source_port` on the wildcard
/// address (`0.0.0.0:source_port` or `[::]:source_port`).
#[cfg(unix)]
pub fn connect_from_source_port(remote: SocketAddr, source_port: u16) -> io::Result<TcpStream> {
    let local = match remote {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), source_port),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), source_port),
    };
    bind_and_connect(local, remote)
}

/// Create a `CLOEXEC` `TcpListener` bound to `addr` with `SO_REUSEADDR`.
#[cfg(unix)]
pub fn bind_tcp_listener_reuseaddr(addr: SocketAddr, backlog: i32) -> io::Result<TcpListener> {
    let family = match addr {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    let fd = stream_socket(family)?;
    set_socket_reuseaddr(&fd, true).map_err(io::Error::from)?;
    bind(&fd, &addr).map_err(io::Error::from)?;
    listen(&fd, backlog).map_err(io::Error::from)?;
    Ok(TcpListener::from(fd))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn connect_from_source_port_pins_client_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let server_addr = listener.local_addr().expect("server addr");

        // Probe a port in the standard frontdoor source-port range to avoid collisions.
        let mut connected = None;
        let base = 47900u16 + (std::process::id() % 800) as u16;
        for offset in 0..50u16 {
            let port = base + offset;
            match connect_from_source_port(server_addr, port) {
                Ok(stream) => {
                    connected = Some((port, stream));
                    break;
                }
                Err(e) if is_source_port_busy(&e) => continue,
                Err(e) => panic!("unexpected connect error on port {port}: {e}"),
            }
        }
        let (chosen_port, stream) = connected.expect("should bind an available source port");
        assert_eq!(stream.local_addr().expect("local addr").port(), chosen_port);
        let (_peer, peer_addr) = listener.accept().expect("accept");
        assert_eq!(peer_addr.port(), chosen_port);
    }

    #[test]
    fn bind_tcp_listener_reuseaddr_assigns_ephemeral_port() {
        let listener =
            bind_tcp_listener_reuseaddr("127.0.0.1:0".parse().unwrap(), 16).expect("bind");
        assert!(listener.local_addr().unwrap().port() > 0);
    }
}
