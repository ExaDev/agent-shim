//! Buffered prefix reader prepended ahead of an async socket (replaces Node `socket.unshift`).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// An async stream wrapper that yields any unconsumed `prefix` bytes before
/// delegating reads to `inner`. Writes, flushes, and shutdowns pass straight through.
#[derive(Debug)]
pub struct PrefixedIo<T> {
    prefix: Bytes,
    inner: T,
}

impl<T> PrefixedIo<T> {
    /// Prepends `prefix` ahead of `inner`.
    #[must_use]
    pub const fn new(prefix: Bytes, inner: T) -> Self {
        Self { prefix, inner }
    }

    /// Borrows the underlying stream.
    #[must_use]
    pub const fn get_ref(&self) -> &T {
        &self.inner
    }

    /// Mutably borrows the underlying stream.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Consumes the wrapper and returns `(remaining_prefix, inner)`.
    #[must_use]
    pub fn into_parts(self) -> (Bytes, T) {
        (self.prefix, self.inner)
    }

    /// Consumes the wrapper and returns the inner stream, discarding any unread prefix.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for PrefixedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let take = buf.remaining().min(self.prefix.len());
            let chunk = self.prefix.split_to(take);
            buf.put_slice(&chunk);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn prefixed_io_drains_prefix_across_partial_reads_then_reads_and_writes_inner() {
        let (mut peer, local) = tokio::io::duplex(1024);
        peer.write_all(b"world!").await.unwrap();
        peer.shutdown().await.unwrap();

        let mut io = PrefixedIo::new(Bytes::from_static(b"hello "), local);
        let mut head = [0u8; 4];
        io.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"hell");

        let mut rest = String::new();
        io.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "o world!");
    }

    #[tokio::test]
    async fn prefixed_io_passes_writes_through_to_inner() {
        let (mut peer, local) = tokio::io::duplex(1024);
        let mut io = PrefixedIo::new(Bytes::from_static(b"unused"), local);
        io.write_all(b"ping").await.unwrap();
        io.flush().await.unwrap();

        let mut got = [0u8; 4];
        peer.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
    }
}
