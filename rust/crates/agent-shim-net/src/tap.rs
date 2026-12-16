//! Byte-level stream tap, passthrough observer traits, capture seam, and
//! bidirectional stream pump matching `src/frontdoor/tap.ts` and `capture.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use http::HeaderMap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Direction of a chunk observed on a tapped byte stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamDirection {
    ClientToServer,
    ServerToClient,
}

/// Additive observer receiving raw chunks of a tapped stream (ALPN tap or WebSocket upgrade).
pub trait StreamTap: Send + Sync {
    fn on_chunk(&self, direction: StreamDirection, chunk: &[u8]);
    fn on_end(&self);
}

/// Additive observer receiving forwarded HTTP request/response chunks.
pub trait PassthroughObserver: Send + Sync {
    fn on_request_chunk(&self, chunk: &[u8]);
    fn on_request_end(&self);
    fn on_response(&self, status: u16, headers: &HeaderMap);
    fn on_response_chunk(&self, chunk: &[u8]);
    fn on_end(&self);
}

/// Diagnostic capture hook invoked by the CONNECT surface (`src/frontdoor/capture.ts`).
pub trait ConnectCapture: Send + Sync {
    fn tap_stream(&self, host: &str) -> Option<Arc<dyn StreamTap>>;
    fn connect(&self, host: &str, port: u16, intercepted: bool);
    fn refused_tunnel(&self, host: &str, port: u16);
    fn observe_passthrough(
        &self,
        method: &str,
        target: &str,
        headers: &HeaderMap,
    ) -> Arc<dyn PassthroughObserver>;
    fn routed_forward(&self, method: &str, target: &str, headers: &HeaderMap);
    fn upgrade(&self, method: &str, target: &str, headers: &HeaderMap);
}

struct TapEndGuard {
    tap: Option<Arc<dyn StreamTap>>,
    ended: AtomicBool,
}

impl TapEndGuard {
    fn finish(&self) {
        if !self.ended.swap(true, Ordering::SeqCst)
            && let Some(ref tap) = self.tap
        {
            tap.on_end();
        }
    }
}

impl Drop for TapEndGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

async fn pump_half<R, W>(
    mut reader: R,
    mut writer: W,
    dir: StreamDirection,
    tap: Option<&Arc<dyn StreamTap>>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => {
                let _ = writer.shutdown().await;
                break;
            }
            Ok(n) => {
                let slice = &buf[..n];
                if let Some(t) = tap {
                    t.on_chunk(dir, slice);
                }
                if writer.write_all(slice).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Pumps bytes bidirectionally between `client` and `upstream`, optionally writing
/// `prefix_to_upstream` first and teeing chunks in both directions into `tap`.
/// Either half closing or erroring terminates the other half immediately and fires `tap.on_end()` once.
pub async fn pump_bidirectional<A, B>(
    client: A,
    mut upstream: B,
    prefix_to_upstream: Bytes,
    tap: Option<Arc<dyn StreamTap>>,
) where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let guard = TapEndGuard {
        tap: tap.clone(),
        ended: AtomicBool::new(false),
    };
    if !prefix_to_upstream.is_empty() {
        if upstream.write_all(&prefix_to_upstream).await.is_err() {
            return;
        }
        if upstream.flush().await.is_err() {
            return;
        }
    }

    let (c_read, c_write) = tokio::io::split(client);
    let (u_read, u_write) = tokio::io::split(upstream);

    tokio::select! {
        () = pump_half(c_read, u_write, StreamDirection::ClientToServer, tap.as_ref()) => {}
        () = pump_half(u_read, c_write, StreamDirection::ServerToClient, tap.as_ref()) => {}
    }

    guard.finish();
}
