//! The transport-agnostic edge connection abstraction and its QUIC and
//! HTTP/2 implementations.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::control::{self, RegistrationOptions};
use crate::edge::event::Event;
#[cfg(feature = "h2-edge")]
use crate::edge::transport::h2::{H2EdgeConnection, H2Shared};
#[cfg(quic_any)]
use crate::edge::transport::quic::QuicConnection;
#[cfg(quic_any)]
use crate::edge::transport::quic::serve;
use crate::error::Error;
use crate::error::Result;
use crate::origin::Origin;
use crate::tunnel::Tunnel;

/// The outcome of a single connection-and-serve attempt.
pub(crate) struct ServeAttempt {
    pub result: Result<()>,
    /// When the connection registered successfully, used to reset the
    /// reconnect backoff after a healthy connection period.
    pub registered_at: Option<std::time::Instant>,
    /// Whether the QUIC connection ended with an idle timeout, which
    /// cloudflared treats as an immediate reason to fall back to HTTP/2.
    pub quic_timed_out: bool,
}

impl ServeAttempt {
    pub(crate) fn failed(error: Error) -> Self {
        Self {
            result: Err(error),
            registered_at: None,
            quic_timed_out: false,
        }
    }
}

/// Tracks active registered connections across HA workers and fires
/// `on_connected` whenever the active count transitions from `0` to `1`.
pub(crate) struct ActiveConnectionTracker {
    active_connections: AtomicUsize,
    on_connected: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ActiveConnectionTracker {
    pub(crate) fn new(on_connected: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            active_connections: AtomicUsize::new(0),
            on_connected,
        }
    }

    pub(crate) fn register(self: &Arc<Self>) -> ActiveConnectionGuard {
        let previous = self.active_connections.fetch_add(1, Ordering::AcqRel);
        if previous == 0
            && let Some(ref on_connected) = self.on_connected
        {
            on_connected();
        }
        ActiveConnectionGuard {
            tracker: Arc::clone(self),
        }
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.active_connections.load(Ordering::Acquire)
    }
}

/// RAII guard that decrements `active_connections` when a registered edge
/// connection ends.
pub(crate) struct ActiveConnectionGuard {
    tracker: Arc<ActiveConnectionTracker>,
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        self.tracker
            .active_connections
            .fetch_sub(1, Ordering::AcqRel);
    }
}

/// Parameters an established edge connection needs to register, serve, and
/// shut down.
pub(crate) struct EdgeRunParameters {
    /// The edge address (used as the QUIC `originLocalIp`).
    #[cfg_attr(not(quic_any), allow(dead_code))]
    pub edge: SocketAddr,
    pub tunnel: Arc<Tunnel>,
    pub origin: Arc<Origin>,
    pub shutdown: Arc<Event>,
    pub configuration_json: Vec<u8>,
    pub grace_period: Duration,
    pub attempt: u32,
    pub conn_index: u8,
    pub configuration_handler: Arc<EdgeConfigurationHandler>,
    pub connection_tracker: Arc<ActiveConnectionTracker>,
}

/// A transport-agnostic edge connection.
///
/// Implementations register via the libcfd-rpc control stream, dispatch
/// request streams to the shared [`Origin`], and keep the connection alive.
/// Shutdown retains ownership through grace-period-bounded cleanup attempts.
/// Dropping a run closes its transport and aborts library-owned tasks.
pub(crate) trait EdgeConnection: Send {
    fn run(
        self: Box<Self>,
        parameters: EdgeRunParameters,
    ) -> Pin<Box<dyn Future<Output = ServeAttempt> + Send + 'static>>;
}

#[cfg(quic_any)]
impl EdgeConnection for QuicConnection {
    fn run(
        self: Box<Self>,
        parameters: EdgeRunParameters,
    ) -> Pin<Box<dyn Future<Output = ServeAttempt> + Send + 'static>> {
        Box::pin(run_quic(self, parameters))
    }
}

#[cfg(quic_any)]
async fn run_quic(
    mut connection: Box<QuicConnection>,
    parameters: EdgeRunParameters,
) -> ServeAttempt {
    let EdgeRunParameters {
        edge,
        tunnel,
        origin,
        shutdown,
        configuration_json,
        grace_period,
        attempt,
        conn_index,
        configuration_handler,
        connection_tracker,
    } = parameters;
    // cloudflared sends the edge address as the QUIC `originLocalIp`.
    let registration_options = RegistrationOptions {
        origin_local_ip: control::socket_ip_bytes(&edge),
        number_previous_attempts: attempt.min(u8::MAX as u32) as u8,
        conn_index,
        ..Default::default()
    };
    let registration = tokio::select! {
        _ = shutdown.notified() => None,
        result = tokio::time::timeout(
            control::RPC_TIMEOUT,
            control::register(
                &connection,
                &tunnel,
                &registration_options,
                &configuration_json,
            ),
        ) => Some(result),
    };
    let Some(registration) = registration else {
        connection.close_and_wait(grace_period).await;
        return ServeAttempt {
            result: Ok(()),
            registered_at: None,
            quic_timed_out: false,
        };
    };
    let (details, client) = match registration {
        Ok(Ok(registered)) => registered,
        Ok(Err(error)) => return ServeAttempt::failed(error),
        Err(_) => return ServeAttempt::failed(Error::quic("registration timed out")),
    };
    tracing::info!(
        conn_index,
        tunnel_is_remotely_managed = details.tunnel_is_remotely_managed,
        location = %details.location_name,
        "registered with the edge"
    );
    let registered_at = Some(std::time::Instant::now());
    let _connection_guard = connection_tracker.register();

    let connection = Arc::new(*connection);
    let stop_accepting = Arc::new(Event::new());
    let serve_result = {
        let serving = serve::serve_requests(
            connection.clone(),
            origin,
            configuration_handler,
            stop_accepting.clone(),
            grace_period,
        );
        tokio::pin!(serving);
        tokio::select! {
            _ = shutdown.notified() => {
                // The edge routes requests here until it processes unregister, so keep accepting until it answers.
                let unregister = async {
                    let _ = control::unregister(client, grace_period).await;
                    stop_accepting.fire();
                };
                let _ = tokio::join!(unregister, &mut serving);
                None
            }
            result = &mut serving => {
                let _ = control::unregister(client, grace_period).await;
                Some(result)
            }
        }
    };
    let quic_timed_out = connection.timed_out();
    if let Ok(mut connection) = Arc::try_unwrap(connection) {
        connection.close_and_wait(grace_period).await;
    } else {
        tracing::warn!("connection still had active references during shutdown");
    }
    let result = match serve_result {
        None => Ok(()),
        Some(Ok(())) if shutdown.is_fired() => Ok(()),
        Some(Ok(())) => Err(Error::quic("serve loop ended unexpectedly")),
        Some(Err(error)) => Err(error),
    };
    ServeAttempt {
        result,
        registered_at,
        quic_timed_out,
    }
}

#[cfg(feature = "h2-edge")]
impl EdgeConnection for H2EdgeConnection {
    fn run(
        self: Box<Self>,
        parameters: EdgeRunParameters,
    ) -> Pin<Box<dyn Future<Output = ServeAttempt> + Send + 'static>> {
        Box::pin(run_h2(self, parameters))
    }
}

#[cfg(feature = "h2-edge")]
async fn run_h2(connection: Box<H2EdgeConnection>, parameters: EdgeRunParameters) -> ServeAttempt {
    let EdgeRunParameters {
        tunnel,
        origin,
        shutdown,
        configuration_json,
        grace_period,
        attempt,
        conn_index,
        configuration_handler,
        connection_tracker,
        ..
    } = parameters;
    let registration_options = RegistrationOptions {
        origin_local_ip: connection.local_ip.clone(),
        number_previous_attempts: attempt.min(u8::MAX as u32) as u8,
        conn_index,
        ..Default::default()
    };
    let registered = Event::new();
    let registered_wait = registered.clone();
    let shared = Arc::new(H2Shared {
        tunnel,
        origin,
        registration_options: Arc::new(registration_options),
        configuration_json: Arc::new(configuration_json),
        configuration_handler,
        shutdown: shutdown.clone(),
        control_shutdown: Arc::new(Event::new()),
        registered,
        grace_period,
    });
    let serving = connection.serve(shared);
    tokio::pin!(serving);
    let mut registered_at = None;
    let mut _connection_guard = None;
    let serve_result = tokio::select! {
        biased;
        _ = registered_wait.notified() => {
            registered_at = Some(std::time::Instant::now());
            _connection_guard = Some(connection_tracker.register());
            serving.await
        }
        result = &mut serving => result,
    };
    let result = match serve_result {
        Ok(()) if shutdown.is_fired() => Ok(()),
        Ok(()) => Err(Error::h2("edge closed the connection")),
        Err(error) => Err(error),
    };
    ServeAttempt {
        result,
        registered_at,
        quic_timed_out: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn active_connection_tracker_fires_on_reconnect_for_single_connection() {
        let callbacks = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(ActiveConnectionTracker::new(Some(Arc::new({
            let callbacks = callbacks.clone();
            move || {
                callbacks.fetch_add(1, Ordering::SeqCst);
            }
        }))));

        let guard = tracker.register();
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);

        drop(guard);
        assert_eq!(tracker.active_count(), 0);

        let _reconnect_guard = tracker.register();
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(callbacks.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn active_connection_tracker_fires_only_on_zero_to_one_across_ha_workers() {
        let callbacks = Arc::new(AtomicUsize::new(0));
        let tracker = Arc::new(ActiveConnectionTracker::new(Some(Arc::new({
            let callbacks = callbacks.clone();
            move || {
                callbacks.fetch_add(1, Ordering::SeqCst);
            }
        }))));

        let g0 = tracker.register();
        let g1 = tracker.register();
        let g2 = tracker.register();
        let g3 = tracker.register();
        assert_eq!(tracker.active_count(), 4);
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);

        // Dropping and replacing a single connection keeps active_connections > 0.
        drop(g1);
        assert_eq!(tracker.active_count(), 3);
        let g1_reconnected = tracker.register();
        assert_eq!(tracker.active_count(), 4);
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);

        // Dropping all connections resets to 0; the next registration fires again.
        drop(g0);
        drop(g1_reconnected);
        drop(g2);
        drop(g3);
        assert_eq!(tracker.active_count(), 0);

        let _recovered = tracker.register();
        assert_eq!(tracker.active_count(), 1);
        assert_eq!(callbacks.load(Ordering::SeqCst), 2);
    }
}
