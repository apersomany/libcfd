//! Async adapters over HTTP/2 request and response streams.
//!
//! The edge opens HTTP/2 streams toward libcfd (libcfd is the HTTP/2
//! server). For WebSocket, TCP, and control-stream traffic the stream body is
//! a raw bidirectional channel, which these adapters expose through the
//! `futures-io` traits so the RPC client and pumping code can treat it like
//! any byte stream.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_io::{AsyncRead, AsyncWrite};
use h2::RecvStream;
use tokio::sync::oneshot;

const MAXIMUM_DRAIN_BYTES: usize = 512 * 1024;
const DRAIN_READ_TIMEOUT: Duration = Duration::from_millis(500);
const MAXIMUM_DRAIN_TIME: Duration = Duration::from_secs(5);

/// Reads the request body of an HTTP/2 stream.
///
/// Releases flow-control capacity as chunks are consumed so the edge can
/// keep sending.
pub(crate) struct ReceiveStreamReader {
    receive: Option<RecvStream>,
    chunk: Option<Bytes>,
    position: usize,
    eof: bool,
    return_tx: Option<oneshot::Sender<RecvStream>>,
}

impl ReceiveStreamReader {
    pub(crate) fn new(receive: RecvStream) -> Self {
        Self {
            receive: Some(receive),
            chunk: None,
            position: 0,
            eof: false,
            return_tx: None,
        }
    }

    pub(crate) fn with_unread_return(receive: RecvStream) -> (Self, oneshot::Receiver<RecvStream>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                receive: Some(receive),
                chunk: None,
                position: 0,
                eof: false,
                return_tx: Some(tx),
            },
            rx,
        )
    }
}

impl AsyncRead for ReceiveStreamReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            if self.eof {
                return Poll::Ready(Ok(0));
            }
            if let Some(chunk) = self.chunk.take() {
                if self.position < chunk.len() {
                    let bytes_to_copy = std::cmp::min(chunk.len() - self.position, buffer.len());
                    buffer[..bytes_to_copy]
                        .copy_from_slice(&chunk[self.position..self.position + bytes_to_copy]);
                    self.position += bytes_to_copy;
                    if self.position < chunk.len() {
                        self.chunk = Some(chunk);
                    } else {
                        let used = chunk.len();
                        if let Some(receive) = self.receive.as_mut()
                            && let Err(error) = receive.flow_control().release_capacity(used)
                        {
                            return Poll::Ready(Err(io::Error::other(error)));
                        }
                        self.chunk = None;
                        self.position = 0;
                    }
                    return Poll::Ready(Ok(bytes_to_copy));
                }
                self.position = 0;
            }
            let Some(receive) = self.receive.as_mut() else {
                self.eof = true;
                return Poll::Ready(Ok(0));
            };
            match Pin::new(receive).poll_data(context) {
                Poll::Ready(Some(Ok(chunk))) => {
                    self.chunk = Some(chunk);
                }
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(io::Error::other(error)));
                }
                Poll::Ready(None) => {
                    self.eof = true;
                    return Poll::Ready(Ok(0));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Drop for ReceiveStreamReader {
    fn drop(&mut self) {
        if let Some(chunk) = self.chunk.take()
            && let Some(receive) = self.receive.as_mut()
        {
            let _ = receive.flow_control().release_capacity(chunk.len());
        }
        if !self.eof
            && let Some(return_tx) = self.return_tx.take()
            && let Some(receive) = self.receive.take()
        {
            let _ = return_tx.send(receive);
        }
    }
}

/// Drains unread bytes from an HTTP/2 request body within bounded byte,
/// per-read and total time limits, releasing flow-control capacity as chunks
/// arrive.
pub(crate) async fn drain_receive_stream(receive: &mut RecvStream, maximum_time: Duration) {
    let deadline = tokio::time::Instant::now() + maximum_time;
    let mut drained = 0;
    while drained < MAXIMUM_DRAIN_BYTES {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let read_deadline = deadline.min(now + DRAIN_READ_TIMEOUT);
        let step = tokio::time::timeout_at(
            read_deadline,
            std::future::poll_fn(|context| Pin::new(&mut *receive).poll_data(context)),
        )
        .await;
        match step {
            Ok(Some(Ok(chunk))) => {
                let length = chunk.len();
                drained += length;
                let _ = receive.flow_control().release_capacity(length);
            }
            _ => break,
        }
    }
}

/// Answers the request and drains the part of its body that the handler did
/// not read, as soon as the handler drops it. Unread data counts against the
/// connection's receive window, which all streams share, so data left until a
/// long response ends would hold up every other upload.
pub(crate) async fn answer_and_drain(
    answer: impl Future<Output = crate::error::Result<()>>,
    mut unread_body: oneshot::Receiver<RecvStream>,
) -> crate::error::Result<()> {
    tokio::pin!(answer);
    tokio::select! {
        result = &mut answer => {
            result?;
            drain_unread_body(unread_body).await;
            Ok(())
        }
        unread = &mut unread_body => {
            let drain = async {
                if let Ok(mut receive) = unread {
                    drain_receive_stream(&mut receive, MAXIMUM_DRAIN_TIME).await;
                }
            };
            tokio::join!(answer, drain).0
        }
    }
}

/// Waits briefly for the handler to drop an unread request stream and drains
/// its remaining body inside the caller's task.
async fn drain_unread_body(unread_body: oneshot::Receiver<RecvStream>) {
    let Ok(Ok(mut receive)) = tokio::time::timeout(DRAIN_READ_TIMEOUT, unread_body).await else {
        return;
    };
    drain_receive_stream(&mut receive, MAXIMUM_DRAIN_TIME).await;
}

/// Writes to the response body of an HTTP/2 stream with backpressure.
///
/// `send_data` buffers without bound when capacity is not reserved, so
/// capacity is reserved first and `poll_capacity` gates each write.
pub(crate) struct SendStreamWriter {
    send: h2::SendStream<Bytes>,
    closed: bool,
}

impl SendStreamWriter {
    pub(crate) fn new(send: h2::SendStream<Bytes>) -> Self {
        Self {
            send,
            closed: false,
        }
    }

    /// Sends `data` as the rest of the body, without copying it, as
    /// flow-control capacity allows.
    pub(crate) async fn write_bytes(&mut self, mut data: Bytes) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream already closed",
            ));
        }
        const MAXIMUM_WINDOW: usize = (1 << 31) - 1;
        while !data.is_empty() {
            if self.send.capacity() == 0 {
                // h2 narrows this argument to u32 without checking.
                self.send.reserve_capacity(data.len().min(MAXIMUM_WINDOW));
                std::future::poll_fn(|context| self.send.poll_capacity(context))
                    .await
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::ConnectionReset, "stream reset by peer")
                    })?
                    .map_err(io::Error::other)?;
            }
            let length = self.send.capacity().min(data.len());
            if length > 0 {
                let chunk = data.split_to(length);
                self.send
                    .send_data(chunk, false)
                    .map_err(io::Error::other)?;
            }
        }
        Ok(())
    }

    /// Resolves once the peer resets the stream.
    pub(crate) fn poll_reset(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Result<h2::Reason, h2::Error>> {
        self.send.poll_reset(context)
    }
}

impl AsyncWrite for SendStreamWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream already closed",
            )));
        }
        if buffer.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // The edge can shrink the window after `poll_capacity` returns, so check
        // again: `Ok(0)` would tell the caller that the stream is broken.
        let mut capacity = self.send.capacity();
        while capacity == 0 {
            self.send.reserve_capacity(buffer.len());
            match self.send.poll_capacity(context) {
                Poll::Ready(Some(Ok(_))) => {}
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "stream reset by peer",
                    )));
                }
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(io::Error::other(error)));
                }
                Poll::Pending => return Poll::Pending,
            }
            capacity = self.send.capacity();
        }
        let bytes_to_write = std::cmp::min(buffer.len(), capacity);
        match self
            .send
            .send_data(Bytes::copy_from_slice(&buffer[..bytes_to_write]), false)
        {
            Ok(()) => Poll::Ready(Ok(bytes_to_write)),
            Err(error) => Poll::Ready(Err(io::Error::other(error))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.closed {
            self.closed = true;
            let _ = self.send.send_data(Bytes::new(), true);
        }
        Poll::Ready(Ok(()))
    }
}

/// A bidirectional stream over an HTTP/2 request/response pair, used to
/// carry the registration RPC on the control-stream request.
pub(crate) struct H2Bidirectional {
    read: ReceiveStreamReader,
    write: SendStreamWriter,
}

impl H2Bidirectional {
    pub(crate) fn new(receive: RecvStream, send: h2::SendStream<Bytes>) -> Self {
        Self {
            read: ReceiveStreamReader::new(receive),
            write: SendStreamWriter::new(send),
        }
    }
}

impl AsyncRead for H2Bidirectional {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().read).poll_read(context, buffer)
    }
}

impl AsyncWrite for H2Bidirectional {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().write).poll_write(context, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_flush(context)
    }

    fn poll_close(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_close(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_DRAIN_TIME: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn draining_a_slowly_sent_body_stops_after_a_bounded_time() {
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let mut server = h2::server::handshake(server_stream).await.unwrap();
            let Some(Ok((request, _respond))) = server.accept().await else {
                panic!("expected incoming HTTP/2 request");
            };
            let mut body = request.into_body();
            tokio::spawn(async move { while server.accept().await.is_some() {} });
            drain_receive_stream(&mut body, TEST_DRAIN_TIME).await;
        });

        let (mut client, client_connection) = h2::client::handshake(client_stream).await.unwrap();
        tokio::spawn(async move {
            let _ = client_connection.await;
        });
        let (_response, mut send_stream) = client
            .send_request(
                http::Request::post("http://example.com/").body(()).unwrap(),
                false,
            )
            .unwrap();
        // One byte well inside each per-read timeout, for as long as the drain reads.
        tokio::spawn(async move {
            loop {
                if send_stream
                    .send_data(Bytes::from_static(b"x"), false)
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });

        tokio::time::timeout(TEST_DRAIN_TIME * 10, server_task)
            .await
            .expect("a slowly sent body kept the drain running")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn writes_survive_the_edge_shrinking_the_window() {
        use futures_util::AsyncWriteExt as _;

        const STREAMS: usize = 32;
        const BODY_BYTES: usize = 8 * 1024 * 1024;
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let writing = tokio::spawn(async move {
            let mut server = h2::server::handshake(server_stream).await.unwrap();
            let mut writers = tokio::task::JoinSet::new();
            for _ in 0..STREAMS {
                let (_request, mut respond) = server.accept().await.unwrap().unwrap();
                writers.spawn(async move {
                    let send = respond.send_response(http::Response::new(()), false);
                    let mut writer = SendStreamWriter::new(send.unwrap());
                    writer.write_all(&vec![0u8; BODY_BYTES]).await?;
                    writer.close().await
                });
            }
            tokio::spawn(async move { while server.accept().await.is_some() {} });
            writers.join_all().await
        });

        let (mut client, mut connection) = h2::client::handshake(client_stream).await.unwrap();
        tokio::spawn(async move {
            // The edge keeps changing SETTINGS_INITIAL_WINDOW_SIZE.
            for size in [0, 16_384].into_iter().cycle() {
                let _ = connection.set_initial_window_size(size);
                tokio::select! {
                    _ = &mut connection => break,
                    _ = tokio::task::yield_now() => {}
                }
            }
        });
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..STREAMS {
            let request = http::Request::get("http://example.com/").body(()).unwrap();
            let (response, _send) = client.send_request(request, true).unwrap();
            readers.spawn(async move {
                let mut body = response.await.unwrap().into_body();
                while let Some(Ok(chunk)) = body.data().await {
                    let _ = body.flow_control().release_capacity(chunk.len());
                }
            });
        }
        readers.join_all().await;
        for result in writing.await.unwrap() {
            result.expect("a write failed");
        }
    }

    #[tokio::test]
    async fn dropping_reader_returns_stream_and_caller_drains_unread_body() {
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(async move {
            let mut server = h2::server::handshake(server_stream).await.unwrap();
            let Some(Ok((request, mut respond))) = server.accept().await else {
                panic!("expected incoming HTTP/2 request");
            };
            let (_parts, body) = request.into_parts();
            let (reader, mut unread_body) = ReceiveStreamReader::with_unread_return(body);
            drop(reader);

            let mut returned = unread_body
                .try_recv()
                .expect("drop should return unread stream without spawning a drain task");
            assert!(
                !returned.is_end_stream(),
                "unread request body should not have been drained in Drop"
            );

            respond
                .send_response(http::Response::new(()), true)
                .unwrap();

            let mut drain_task = tokio::spawn(async move {
                drain_receive_stream(&mut returned, MAXIMUM_DRAIN_TIME).await;
                assert!(returned.is_end_stream());
            });
            tokio::select! {
                result = &mut drain_task => result.unwrap(),
                _ = std::future::poll_fn(|context| server.poll_closed(context)) => {
                    drain_task.await.unwrap();
                }
            }
        });

        let (mut client, client_connection) = h2::client::handshake(client_stream).await.unwrap();
        let client_driver = tokio::spawn(async move {
            let _ = client_connection.await;
        });

        let (response_future, mut send_stream) = client
            .send_request(
                http::Request::post("http://example.com/").body(()).unwrap(),
                false,
            )
            .unwrap();

        // Exceed the default 64 KiB stream window so the send completes only
        // once the server's drain releases flow-control capacity.
        let mut remaining = Bytes::from(vec![b'x'; 80 * 1024]);
        while !remaining.is_empty() {
            send_stream.reserve_capacity(remaining.len());
            let available = std::future::poll_fn(|context| send_stream.poll_capacity(context))
                .await
                .expect("stream capacity channel open")
                .expect("stream capacity available");
            let piece = remaining.split_to(remaining.len().min(available));
            send_stream.send_data(piece, remaining.is_empty()).unwrap();
        }

        let response = response_future.await.unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        drop(client);
        server_task.await.unwrap();
        client_driver.await.unwrap();
    }
}
