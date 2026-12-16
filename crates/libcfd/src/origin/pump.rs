//! Bidirectional byte pumping and WebSocket handshake helpers.

use futures_util::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::origin::stream::Stream;

/// Pumps bytes in both directions between an origin stream and the edge
/// stream until both directions reach the end.
///
/// Mirrors cloudflared's `PipeBidirectional`: each direction closes only
/// its own destination write side when the source ends, and the other
/// direction keeps pumping until it ends as well. The directions run
/// concurrently, so a destination that stops reading never stalls the other
/// direction.
#[cfg_attr(not(edge_connection), allow(dead_code))]
pub(crate) async fn pump<R, W>(origin: Stream, edge_read: R, edge_write: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut origin_read, mut origin_write) = origin.into_parts();
    let mut edge_read = edge_read;
    let mut edge_write = edge_write;
    // Borrow the halves so none is dropped before both directions end.
    futures_util::future::join(
        copy_until_end(&mut edge_read, &mut origin_write, Direction::EdgeToOrigin),
        copy_until_end(&mut origin_read, &mut edge_write, Direction::OriginToEdge),
    )
    .await;
}

#[derive(Debug, Clone, Copy)]
enum Direction {
    EdgeToOrigin,
    OriginToEdge,
}

/// Copies `source` into `destination` and closes `destination` when
/// `source` ends or either side fails, as cloudflared does, so the peer
/// behind `destination` sees the end instead of waiting forever.
async fn copy_until_end<R, W>(source: &mut R, destination: &mut W, direction: Direction)
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = vec![0u8; 8192].into_boxed_slice();
    loop {
        match source.read(&mut buffer).await {
            Ok(0) => break,
            Ok(bytes_read) => {
                if let Err(error) = destination.write_all(&buffer[..bytes_read]).await {
                    tracing::debug!(?direction, "pump write failed: {error}");
                    break;
                }
            }
            Err(error) => {
                tracing::debug!(?direction, "pump read failed: {error}");
                break;
            }
        }
    }
    let _ = destination.close().await;
}

/// Computes the RFC 6455 `Sec-WebSocket-Accept` value for a challenge key.
///
/// Consumers implementing [`StreamOrigin<WebSocketResponder>`](crate::StreamOrigin) use
/// this to answer the handshake in their `connect` method.
pub fn websocket_accept(challenge_key: &str) -> String {
    use base64::Engine as _;
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(challenge_key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    use super::*;

    #[tokio::test]
    async fn origin_that_writes_before_reading_does_not_stall_the_pump() {
        const PAYLOAD_BYTES: usize = 64 * 1024;
        let (edge_peer, edge_side) = tokio::io::duplex(64);
        let (origin_side, mut origin_application) = tokio::io::duplex(64);
        let banner: Vec<u8> = (0..PAYLOAD_BYTES).map(|index| index as u8).collect();
        let reply = banner.clone();

        // The origin sends its whole reply before it reads the request.
        let origin = tokio::spawn(async move {
            origin_application.write_all(&reply).await.unwrap();
            origin_application.shutdown().await.unwrap();
            let mut request = Vec::new();
            origin_application.read_to_end(&mut request).await.unwrap();
            request
        });

        let (edge_side_read, edge_side_write) = tokio::io::split(edge_side);
        let pumping = tokio::spawn(pump(
            Stream::from_io(origin_side.compat()),
            edge_side_read.compat(),
            edge_side_write.compat_write(),
        ));

        let (mut edge_peer_read, mut edge_peer_write) = tokio::io::split(edge_peer);
        let request = banner.clone();
        let writer = tokio::spawn(async move {
            edge_peer_write.write_all(&request).await.unwrap();
            edge_peer_write.shutdown().await.unwrap();
        });
        let mut received = Vec::new();
        let received_request = tokio::time::timeout(Duration::from_secs(10), async {
            edge_peer_read.read_to_end(&mut received).await.unwrap();
            writer.await.unwrap();
            pumping.await.unwrap();
            origin.await.unwrap()
        })
        .await
        .expect("pump stalled");
        assert_eq!(received, banner);
        assert_eq!(received_request, banner);
    }

    /// A read half whose stream was reset, as when the edge or the origin
    /// drops a connection abruptly.
    struct ResetReader;

    impl AsyncRead for ResetReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            _buffer: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()))
        }
    }

    #[tokio::test]
    async fn edge_reset_ends_the_origin_stream() {
        let (origin_side, mut origin_application) = tokio::io::duplex(64);
        // The origin waits for the client to finish before it closes.
        let origin = tokio::spawn(async move {
            let mut request = Vec::new();
            origin_application.read_to_end(&mut request).await.unwrap();
            origin_application.shutdown().await.unwrap();
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            pump(
                Stream::from_io(origin_side.compat()),
                ResetReader,
                futures_util::io::sink(),
            ),
        )
        .await
        .expect("pump kept the origin open after the edge reset the stream");
        origin.await.unwrap();
    }

    #[tokio::test]
    async fn origin_read_failure_ends_the_edge_stream() {
        let (edge_peer, edge_side) = tokio::io::duplex(64);
        let (edge_side_read, edge_side_write) = tokio::io::split(edge_side);
        // The edge client waits for the response to end before it closes.
        let client = tokio::spawn(async move {
            let (mut read, mut write) = tokio::io::split(edge_peer);
            let mut response = Vec::new();
            read.read_to_end(&mut response).await.unwrap();
            write.shutdown().await.unwrap();
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            pump(
                Stream::new(ResetReader, futures_util::io::sink()),
                edge_side_read.compat(),
                edge_side_write.compat_write(),
            ),
        )
        .await
        .expect("pump kept the edge stream open after the origin failed");
        client.await.unwrap();
    }
}
