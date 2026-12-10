//! Async stream adapter over a quiche stream.
//!
//! Provides `futures_io::AsyncRead`/`AsyncWrite` over a single QUIC stream
//! so the RPC client and request serving code can treat it like any byte
//! stream. All access to the quiche connection is serialized through the
//! shared `Inner` mutex; blocked readers/writers register their wakers there
//! and the driver task wakes them as data or flow-control credit arrives.
//!
//! quiche 0.29 semantics used here: `stream_recv` returns `Err(Done)` when no
//! data is currently available, `Ok((0, true))` when the peer's FIN has been
//! consumed, and `Err(InvalidStreamState)` when the stream no longer exists.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures_util::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;

use super::Inner;

#[derive(Clone)]
pub(crate) struct QuicStream {
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
    stream_identifier: u64,
    // EOF belongs to the stream, not one clone: request-body and drain
    // handles may observe the same receive side in succession.
    read_eof: Arc<AtomicBool>,
}

impl QuicStream {
    pub(crate) fn new(
        inner: Arc<Mutex<Inner>>,
        notify: Arc<Notify>,
        stream_identifier: u64,
    ) -> Self {
        Self {
            inner,
            notify,
            stream_identifier,
            read_eof: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The QUIC stream identifier, for diagnostics.
    pub(crate) fn id(&self) -> u64 {
        self.stream_identifier
    }

    /// Sends a FIN for the write side.
    pub(crate) fn finish(&self) {
        let mut guard = self.inner.lock().unwrap();
        if !guard.closed {
            let _ = guard
                .connection
                .stream_send(self.stream_identifier, &[], true);
        }
        drop(guard);
        self.notify.notify_waiters();
    }

    /// Resets the write side (the edge sees a stream reset instead of EOF).
    pub(crate) fn cancel_write(&self) {
        let waker = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.closed {
                let _ = guard.connection.stream_shutdown(
                    self.stream_identifier,
                    quiche::Shutdown::Write,
                    0,
                );
                guard.write_wakers.remove(&self.stream_identifier)
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        self.notify.notify_waiters();
    }

    /// Stops reading, releasing the flow-control window for abandoned data.
    pub(crate) fn stop_read(&self) {
        let mut guard = self.inner.lock().unwrap();
        if !guard.closed {
            let _ =
                guard
                    .connection
                    .stream_shutdown(self.stream_identifier, quiche::Shutdown::Read, 0);
        }
        drop(guard);
        self.notify.notify_waiters();
    }
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "quic connection closed")
}

fn stream_error(error: quiche::Error) -> io::Error {
    match error {
        quiche::Error::InvalidStreamState(_) => {
            io::Error::new(io::ErrorKind::ConnectionAborted, "stream state error")
        }
        other => io::Error::other(other.to_string()),
    }
}

impl AsyncRead for QuicStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut guard = this.inner.lock().unwrap();
        if guard.closed {
            return Poll::Ready(Err(closed_error()));
        }
        if this.read_eof.load(Ordering::Relaxed) {
            return Poll::Ready(Ok(0));
        }
        match guard.connection.stream_recv(this.stream_identifier, buffer) {
            Ok((0, true)) => {
                this.read_eof.store(true, Ordering::Relaxed);
                drop(guard);
                this.notify.notify_waiters();
                return Poll::Ready(Ok(0));
            }
            Ok((bytes_read, finished)) => {
                if finished {
                    this.read_eof.store(true, Ordering::Relaxed);
                }
                drop(guard);
                this.notify.notify_waiters();
                return Poll::Ready(Ok(bytes_read));
            }
            Err(quiche::Error::Done) | Err(quiche::Error::InvalidStreamState(_)) => {}
            Err(error) => return Poll::Ready(Err(stream_error(error))),
        }
        guard
            .read_wakers
            .insert(this.stream_identifier, context.waker().clone());
        drop(guard);
        Poll::Pending
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        {
            let mut guard = this.inner.lock().unwrap();
            if guard.closed {
                return Poll::Ready(Err(closed_error()));
            }
            match guard
                .connection
                .stream_send(this.stream_identifier, buffer, false)
            {
                Ok(bytes_written) => {
                    drop(guard);
                    this.notify.notify_waiters();
                    return Poll::Ready(Ok(bytes_written));
                }
                Err(quiche::Error::Done) => {}
                Err(quiche::Error::InvalidStreamState(_)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "stream is not open",
                    )));
                }
                Err(error) => return Poll::Ready(Err(stream_error(error))),
            }
            // Calling stream_writable registers this stream so quiche's writable() iterator will yield it.
            let _ = guard
                .connection
                .stream_writable(this.stream_identifier, buffer.len());
            guard
                .write_wakers
                .insert(this.stream_identifier, context.waker().clone());
            drop(guard);
            Poll::Pending
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.finish();
        Poll::Ready(Ok(()))
    }
}
