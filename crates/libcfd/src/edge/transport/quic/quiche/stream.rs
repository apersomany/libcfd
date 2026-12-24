//! Async stream adapter over a quiche stream.
//!
//! Provides `futures_io::AsyncRead`/`AsyncWrite` over a single QUIC stream
//! so the RPC client and request serving code can treat it like any byte
//! stream. All access to the quiche connection is serialized through the
//! shared `Inner` mutex; blocked readers/writers register their wakers there
//! and the driver task wakes them as data or flow-control credit arrives.
//!
//! `stream_recv` returns `Err(Done)` when no
//! data is currently available, `Ok((0, true))` when the peer's FIN has been
//! consumed, and `Err(InvalidStreamState)` when the stream no longer exists.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use futures_util::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;

use super::{FINISHED_STREAMS, Inner};

#[derive(Clone)]
pub(crate) struct QuicStream {
    shared: Arc<Shared>,
}

/// State shared by every handle to one stream. Dropping the last handle
/// releases the stream.
struct Shared {
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
    stream_identifier: u64,
    // EOF belongs to the stream, not one clone: request-body and drain
    // handles may observe the same receive side in succession.
    read_eof: AtomicBool,
    /// The edge reset the stream or libcfd stopped reading it. quiche reports
    /// a reset once and then only that no data is available, so remember it.
    read_failed: AtomicBool,
    finished: AtomicBool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.read_wakers.remove(&self.stream_identifier);
        guard.write_wakers.remove(&self.stream_identifier);
        guard.stop_wakers.remove(&self.stream_identifier);
        // The control stream (id 0) is never handed to the serve loop.
        if self.stream_identifier != 0 {
            guard.accepted.remove(&self.stream_identifier);
        }
        if !guard.closed {
            // Stop the peer sending what nobody will read, and reset a write
            // side that was never finished: a FIN would pass a response cut
            // short (an aborted or panicked task) off as complete. Both are
            // no-ops for a stream already reset or collected.
            if !self.read_eof.load(Ordering::Relaxed) {
                let _ = guard.connection.stream_shutdown(
                    self.stream_identifier,
                    quiche::Shutdown::Read,
                    0,
                );
            }
            if !self.finished.load(Ordering::Relaxed) {
                let _ = guard.connection.stream_shutdown(
                    self.stream_identifier,
                    quiche::Shutdown::Write,
                    0,
                );
            }
        }
        drop(guard);
        self.notify.notify_one();
    }
}

impl QuicStream {
    pub(crate) fn new(
        inner: Arc<Mutex<Inner>>,
        notify: Arc<Notify>,
        stream_identifier: u64,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                inner,
                notify,
                stream_identifier,
                read_eof: AtomicBool::new(false),
                read_failed: AtomicBool::new(false),
                finished: AtomicBool::new(false),
            }),
        }
    }

    /// The QUIC stream identifier, for diagnostics.
    pub(crate) fn id(&self) -> u64 {
        self.shared.stream_identifier
    }

    /// Sends a FIN for the write side.
    pub(crate) fn finish(&self) {
        self.shared.finished.store(true, Ordering::Relaxed);
        let mut guard = self.shared.inner.lock().unwrap();
        if !guard.closed {
            let _ = guard
                .connection
                .stream_send(self.shared.stream_identifier, &[], true);
            // The edge may keep its side of the control stream (id 0) open.
            if self.shared.stream_identifier != 0 {
                if guard.finished.len() == FINISHED_STREAMS {
                    guard.finished.pop_front();
                }
                guard.finished.push_back(self.shared.stream_identifier);
            }
        }
        drop(guard);
        self.shared.notify.notify_one();
    }

    /// Does nothing: quiche does not tell when a stream's data has been
    /// received, so closing the connection waits for that instead.
    pub(crate) async fn delivered(&self) {}

    /// Resets the write side (the edge sees a stream reset instead of EOF).
    pub(crate) fn cancel_write(&self) {
        let waker = {
            let mut guard = self.shared.inner.lock().unwrap();
            if !guard.closed {
                let _ = guard.connection.stream_shutdown(
                    self.shared.stream_identifier,
                    quiche::Shutdown::Write,
                    0,
                );
                guard.write_wakers.remove(&self.shared.stream_identifier)
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        self.shared.notify.notify_one();
    }

    /// Stops reading, releasing the flow-control window for abandoned data.
    pub(crate) fn stop_read(&self) {
        self.shared.read_failed.store(true, Ordering::Relaxed);
        let mut guard = self.shared.inner.lock().unwrap();
        if !guard.closed {
            let _ = guard.connection.stream_shutdown(
                self.shared.stream_identifier,
                quiche::Shutdown::Read,
                0,
            );
        }
        let waker = guard.read_wakers.remove(&self.shared.stream_identifier);
        drop(guard);
        if let Some(waker) = waker {
            waker.wake();
        }
        self.shared.notify.notify_one();
    }

    /// Resolves once the edge stops the write side (STOP_SENDING) or the
    /// stream or connection otherwise ends.
    pub(crate) fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let shared = self.shared.clone();
        std::future::poll_fn(move |context| {
            let mut guard = shared.inner.lock().unwrap();
            if guard.closed {
                return Poll::Ready(());
            }
            // quiche answers a STOP_SENDING with a reset and marks the stream
            // writable, which the driver looks for.
            match guard.connection.stream_capacity(shared.stream_identifier) {
                Ok(_) => {
                    guard
                        .stop_wakers
                        .insert(shared.stream_identifier, context.waker().clone());
                    Poll::Pending
                }
                Err(_) => Poll::Ready(()),
            }
        })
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
        let mut guard = this.shared.inner.lock().unwrap();
        if guard.closed {
            return Poll::Ready(Err(closed_error()));
        }
        if this.shared.read_eof.load(Ordering::Relaxed) {
            return Poll::Ready(Ok(0));
        }
        if this.shared.read_failed.load(Ordering::Relaxed) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "stream was reset or stopped",
            )));
        }
        match guard
            .connection
            .stream_recv(this.shared.stream_identifier, buffer)
        {
            Ok((0, true)) => {
                this.shared.read_eof.store(true, Ordering::Relaxed);
                drop(guard);
                this.shared.notify.notify_one();
                return Poll::Ready(Ok(0));
            }
            Ok((bytes_read, finished)) => {
                if finished {
                    this.shared.read_eof.store(true, Ordering::Relaxed);
                }
                drop(guard);
                this.shared.notify.notify_one();
                return Poll::Ready(Ok(bytes_read));
            }
            Err(quiche::Error::Done) | Err(quiche::Error::InvalidStreamState(_)) => {}
            Err(error) => {
                this.shared.read_failed.store(true, Ordering::Relaxed);
                return Poll::Ready(Err(stream_error(error)));
            }
        }
        guard
            .read_wakers
            .insert(this.shared.stream_identifier, context.waker().clone());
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
            let mut guard = this.shared.inner.lock().unwrap();
            if guard.closed {
                return Poll::Ready(Err(closed_error()));
            }
            match guard
                .connection
                .stream_send(this.shared.stream_identifier, buffer, false)
            {
                Ok(bytes_written) => {
                    drop(guard);
                    this.shared.notify.notify_one();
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
            // Wake for partial writes even if the body is larger than the peer's window.
            // It fails for a stream quiche already released, which stream_send only reports as blocked.
            if let Err(error) = guard
                .connection
                .stream_writable(this.shared.stream_identifier, 1)
            {
                return Poll::Ready(Err(stream_error(error)));
            }
            guard
                .write_wakers
                .insert(this.shared.stream_identifier, context.waker().clone());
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
