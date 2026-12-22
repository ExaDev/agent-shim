//! Unix domain socket helpers and `SCM_RIGHTS` file-descriptor passing for
//! zero-downtime `SIGUSR2` frontdoor handover.

#[cfg(unix)]
use std::io::{self, IoSlice, IoSliceMut};
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(unix)]
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

/// Maximum file descriptors transferred in a single `SCM_RIGHTS` control message.
pub const MAX_SCM_RIGHTS_FDS: usize = 16;

/// Create a connected pair of `CLOEXEC` Unix stream sockets.
#[cfg(unix)]
pub fn unix_socketpair() -> io::Result<(UnixStream, UnixStream)> {
    // The standard library marks both ends close-on-exec on every Unix.
    UnixStream::pair()
}

/// Send `payload` together with `fds` via `SCM_RIGHTS` over a connected Unix
/// stream socket.
///
/// POSIX requires at least 1 data byte when sending ancillary control messages;
/// if `payload` is empty, a single `0u8` byte is transmitted instead.
#[cfg(unix)]
pub fn send_fds(sock: &UnixStream, payload: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
    if fds.len() > MAX_SCM_RIGHTS_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("too many fds for SCM_RIGHTS: {}", fds.len()),
        ));
    }
    let data = if payload.is_empty() {
        &[0u8][..]
    } else {
        payload
    };
    let iov = [IoSlice::new(data)];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other(
            "failed to encode SCM_RIGHTS control message",
        ));
    }
    rustix::io::retry_on_intr(|| sendmsg(sock.as_fd(), &iov, &mut control, SendFlags::empty()))
        .map_err(io::Error::from)
}

/// The flag that marks a received descriptor close-on-exec as it arrives. Apple systems have none, so there they are marked straight afterwards.
#[cfg(unix)]
const fn received_cloexec() -> RecvFlags {
    #[cfg(target_vendor = "apple")]
    {
        RecvFlags::empty()
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        RecvFlags::CMSG_CLOEXEC
    }
}

/// Receive payload bytes and any transferred file descriptors (`SCM_RIGHTS`)
/// from a connected Unix stream socket.
#[cfg(unix)]
pub fn recv_fds(sock: &UnixStream, payload_buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    if payload_buf.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "payload_buf must be non-empty",
        ));
    }
    let mut iov = [IoSliceMut::new(payload_buf)];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let msg = rustix::io::retry_on_intr(|| {
        recvmsg(
            sock.as_fd(),
            &mut iov,
            &mut control,
            received_cloexec(),
        )
    })
    .map_err(io::Error::from)?;

    let mut fds = Vec::new();
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(iter) = item {
            fds.extend(iter);
        }
    }
    #[cfg(target_vendor = "apple")]
    for fd in &fds {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).map_err(io::Error::from)?;
    }
    Ok((msg.bytes, fds))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn scm_rights_passes_multiple_fds_and_payload() {
        let (tx, rx) = unix_socketpair().expect("socketpair");

        let dir = std::env::temp_dir();
        let path_a = dir.join(format!("agent-shim-os-ipc-a-{}.tmp", std::process::id()));
        let path_b = dir.join(format!("agent-shim-os-ipc-b-{}.tmp", std::process::id()));

        let mut fa = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path_a)
            .expect("open temp a");
        fa.write_all(b"alpha").expect("write a");
        fa.seek(SeekFrom::Start(0)).expect("seek a");

        let mut fb = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path_b)
            .expect("open temp b");
        fb.write_all(b"beta").expect("write b");
        fb.seek(SeekFrom::Start(0)).expect("seek b");

        let payload = br#"{"v":1,"listeners":2}"#;
        let sent = send_fds(&tx, payload, &[fa.as_fd(), fb.as_fd()]).expect("send_fds");
        assert_eq!(sent, payload.len());
        drop(fa);
        drop(fb);

        let mut buf = [0u8; 128];
        let (n, mut fds) = recv_fds(&rx, &mut buf).expect("recv_fds");
        assert_eq!(&buf[..n], payload);
        assert_eq!(fds.len(), 2);

        let mut recv_b = File::from(fds.pop().unwrap());
        let mut recv_a = File::from(fds.pop().unwrap());

        let mut s_a = String::new();
        let mut s_b = String::new();
        recv_a.read_to_string(&mut s_a).expect("read a");
        recv_b.read_to_string(&mut s_b).expect("read b");
        assert_eq!(s_a, "alpha");
        assert_eq!(s_b, "beta");

        let _ = std::fs::remove_file(&path_a);
        let _ = std::fs::remove_file(&path_b);
    }
}
