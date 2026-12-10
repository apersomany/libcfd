//! Bidirectional byte pumping and WebSocket handshake helpers.

use futures_util::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::origin::stream::Stream;

/// Pumps bytes in both directions between an origin stream and the edge
/// stream until both directions reach the end.
///
/// Mirrors cloudflared's `PipeBidirectional`: each direction closes only
/// its own destination write side when the source ends, and the other
/// direction keeps pumping until it ends as well.
#[cfg_attr(not(edge_connection), allow(dead_code))]
pub(crate) async fn pump<R, W>(origin: Stream, edge_read: R, edge_write: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut origin_read, mut origin_write) = origin.into_parts();
    let mut edge_read = edge_read;
    let mut edge_write = edge_write;
    let mut edge_done = false;
    let mut origin_done = false;
    let mut edge_buffer = vec![0u8; 8192].into_boxed_slice();
    let mut origin_buffer = vec![0u8; 8192].into_boxed_slice();
    loop {
        if edge_done && origin_done {
            break;
        }
        tokio::select! {
            read = edge_read.read(&mut edge_buffer), if !edge_done => {
                match read {
                    Ok(0) => {
                        edge_done = true;
                        let _ = origin_write.close().await;
                    }
                    Ok(bytes_read) => {
                        if let Err(error) = origin_write.write_all(&edge_buffer[..bytes_read]).await {
                            tracing::debug!("origin write failed: {error}");
                            edge_done = true;
                        }
                    }
                    Err(error) => {
                        tracing::debug!("edge read failed: {error}");
                        edge_done = true;
                    }
                }
            }
            read = origin_read.read(&mut origin_buffer), if !origin_done => {
                match read {
                    Ok(0) => {
                        origin_done = true;
                        let _ = edge_write.close().await;
                    }
                    Ok(bytes_read) => {
                        if let Err(error) = edge_write.write_all(&origin_buffer[..bytes_read]).await {
                            tracing::debug!("edge write failed: {error}");
                            origin_done = true;
                        }
                    }
                    Err(error) => {
                        tracing::debug!("origin read failed: {error}");
                        origin_done = true;
                    }
                }
            }
        }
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
