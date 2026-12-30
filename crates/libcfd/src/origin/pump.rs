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
/// direction. Once reading from or writing to the edge fails, the visitor is
/// gone and the pump ends without waiting for the origin.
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
    let _ = futures_util::future::try_join(
        copy_until_end(&mut edge_read, &mut origin_write, Direction::EdgeToOrigin),
        copy_until_end(&mut origin_read, &mut edge_write, Direction::OriginToEdge),
    )
    .await;
}

/// The edge's side of the stream failed.
struct EdgeFailed;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Direction {
    EdgeToOrigin,
    OriginToEdge,
}

/// Copies `source` into `destination` and closes `destination` when
/// `source` ends or either side fails, as cloudflared does, so the peer
/// behind `destination` sees the end instead of waiting forever.
async fn copy_until_end<R, W>(
    source: &mut R,
    destination: &mut W,
    direction: Direction,
) -> Result<(), EdgeFailed>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = CopyBuffer::new();
    let mut edge_failed = false;
    loop {
        match source.read(buffer.as_mut()).await {
            Ok(0) => break,
            Ok(bytes_read) => {
                let data = buffer.filled(bytes_read);
                // Flush each piece: a buffered destination, such as a TLS
                // stream whose socket is full, may hold it back otherwise.
                let written = async {
                    destination.write_all(data).await?;
                    destination.flush().await
                };
                if let Err(error) = written.await {
                    tracing::debug!(?direction, "pump write failed: {error}");
                    edge_failed = direction == Direction::OriginToEdge;
                    break;
                }
            }
            Err(error) => {
                tracing::debug!(?direction, "pump read failed: {error}");
                edge_failed = direction == Direction::EdgeToOrigin;
                break;
            }
        }
    }
    let _ = destination.close().await;
    if edge_failed { Err(EdgeFailed) } else { Ok(()) }
}

/// A copy buffer that starts at [`CopyBuffer::INITIAL`] bytes and doubles,
/// up to [`CopyBuffer::MAXIMUM`], each time a read fills it. An idle or
/// chatty stream (an event stream, a WebSocket) keeps a small buffer, and a
/// bulk transfer moves data in large pieces with fewer wake-ups and frames.
#[cfg_attr(not(edge_connection), allow(dead_code))]
pub(crate) struct CopyBuffer {
    buffer: Vec<u8>,
}

#[cfg_attr(not(edge_connection), allow(dead_code))]
impl CopyBuffer {
    pub(crate) const INITIAL: usize = 8 * 1024;
    pub(crate) const MAXIMUM: usize = 64 * 1024;

    pub(crate) fn new() -> Self {
        Self {
            buffer: vec![0u8; Self::INITIAL],
        }
    }

    /// The buffer to read into.
    pub(crate) fn as_mut(&mut self) -> &mut [u8] {
        &mut self.buffer
    }

    /// Returns the `length` bytes just read, and grows the buffer for the
    /// next read if this one filled it.
    pub(crate) fn filled(&mut self, length: usize) -> &[u8] {
        if length == self.buffer.len() && self.buffer.len() < Self::MAXIMUM {
            let grown = (self.buffer.len() * 2).min(Self::MAXIMUM);
            // The bytes just read keep their place at the front.
            self.buffer.resize(grown, 0);
        }
        &self.buffer[..length]
    }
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

    /// Buffered writers (a `BufWriter`, or a TLS stream whose socket is full)
    /// hold bytes back until they are flushed.
    #[tokio::test]
    async fn bytes_reach_an_origin_behind_a_buffered_writer() {
        let (mut edge_peer, edge_side) = tokio::io::duplex(64);
        let (origin_side, mut origin_application) = tokio::io::duplex(64);
        let (origin_read, origin_write) = tokio::io::split(origin_side);
        let origin = Stream::new(
            origin_read.compat(),
            tokio::io::BufWriter::new(origin_write).compat_write(),
        );
        let (edge_side_read, edge_side_write) = tokio::io::split(edge_side);
        let _pumping = tokio::spawn(pump(
            origin,
            edge_side_read.compat(),
            edge_side_write.compat_write(),
        ));

        edge_peer.write_all(b"ping").await.unwrap();
        let mut received = [0u8; 4];
        tokio::time::timeout(
            Duration::from_secs(2),
            origin_application.read_exact(&mut received),
        )
        .await
        .expect("the origin never received the bytes")
        .unwrap();
        assert_eq!(&received, b"ping");
    }

    /// A read half whose stream was reset, as when the edge or the origin
    /// drops a connection abruptly.
    #[test]
    fn copy_buffer_grows_only_when_reads_fill_it() {
        let mut buffer = CopyBuffer::new();
        assert_eq!(buffer.as_mut().len(), CopyBuffer::INITIAL);
        buffer.as_mut()[0] = 7;
        assert_eq!(buffer.filled(100), &buffer_contents(100, 7)[..]);
        assert_eq!(buffer.as_mut().len(), CopyBuffer::INITIAL);
        let mut length = CopyBuffer::INITIAL;
        while length < CopyBuffer::MAXIMUM {
            buffer.as_mut()[0] = 9;
            assert_eq!(
                buffer.filled(length)[0],
                9,
                "the bytes read must survive growing"
            );
            length *= 2;
            assert_eq!(buffer.as_mut().len(), length.min(CopyBuffer::MAXIMUM));
        }
        buffer.filled(CopyBuffer::MAXIMUM);
        assert_eq!(buffer.as_mut().len(), CopyBuffer::MAXIMUM);
    }

    fn buffer_contents(length: usize, first: u8) -> Vec<u8> {
        let mut contents = vec![0u8; length];
        contents[0] = first;
        contents
    }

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
    async fn edge_reset_ends_the_stream_when_the_origin_stays_idle() {
        // The origin neither reads, writes nor closes.
        let (origin_side, _origin_application) = tokio::io::duplex(64);
        tokio::time::timeout(
            Duration::from_secs(2),
            pump(
                Stream::from_io(origin_side.compat()),
                ResetReader,
                futures_util::io::sink(),
            ),
        )
        .await
        .expect("pump waited for the origin after the edge reset the stream");
    }

    /// A write half the edge stopped, as when the visitor disconnects.
    struct StoppedWriter;

    impl AsyncWrite for StoppedWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
            _buffer: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn edge_stop_ends_the_stream_when_the_origin_waits_for_its_replies_to_be_read() {
        // Like an echo server: it reads no further until its reply is taken.
        let (origin_side, mut origin_application) = tokio::io::duplex(64);
        let _origin = tokio::spawn(async move {
            let mut buffer = [0u8; 16];
            while let Ok(length @ 1..) = origin_application.read(&mut buffer).await {
                if origin_application
                    .write_all(&buffer[..length])
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        tokio::time::timeout(
            Duration::from_secs(2),
            pump(
                Stream::from_io(origin_side.compat()),
                futures_util::io::repeat(7).take(4096),
                StoppedWriter,
            ),
        )
        .await
        .expect("pump stayed blocked after the edge stopped the stream");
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
