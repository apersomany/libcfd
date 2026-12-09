//! Tunnel run scaffolding for the live tests: start a tunnel, poll the
//! public hostname, and shut down with a bounded wait.
//!
//! Every run holds the exclusive live-state lock, so concurrent test
//! processes or threads never register the same tunnel twice. A failed run
//! against a cached quick tunnel invalidates the cache and retries once
//! with a freshly created tunnel. Shutdown awaits the connector's unregister,
//! drain, and connection/serving task cleanup within `SHUTDOWN_TIMEOUT`,
//! though completion of every in-flight request is not guaranteed.

use std::sync::Arc;
#[cfg(feature = "named-tunnel")]
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(feature = "named-tunnel")]
use libcfd::NamedTunnel;
use libcfd::{EdgeConnector, EdgeOptions, Origin, RemoteConfiguration, Transport, Tunnel};
use tokio::sync::oneshot;

#[cfg(feature = "named-tunnel")]
use super::CONFIGURATION_WAIT;
use super::origins::PathEchoOrigin;
#[cfg(quic_quinn)]
use super::origins::WebSocketEchoOrigin;
#[cfg(feature = "named-tunnel")]
use super::state::StateLock;
#[cfg(feature = "quick-tunnel")]
use super::state::quick_tunnel;
use super::{POLL_INTERVAL, POLL_TIMEOUT, SHUTDOWN_TIMEOUT};

/// A running tunnel task plus its shutdown signal.
pub struct TunnelRun {
    task: tokio::task::JoinHandle<Result<(), libcfd::Error>>,
    shutdown: oneshot::Sender<()>,
}

/// Starts a tunnel run on a new task. The caller must shut it down with
/// [`shutdown_bounded`] even on failure.
pub fn start(
    tunnel: Tunnel,
    origin: Origin,
    transport: Transport,
    on_remote_configuration: Option<Arc<dyn Fn(RemoteConfiguration) + Send + Sync>>,
) -> TunnelRun {
    let options = EdgeOptions {
        transport,
        connect_timeout: Duration::from_secs(30),
        grace_period: Duration::from_secs(60),
        backoff: Duration::from_secs(1),
        on_remote_configuration,
        ..EdgeOptions::default()
    };
    let connector = EdgeConnector::new(options);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let shutdown = async move {
        let _ = shutdown_rx.await;
    };
    let task = tokio::spawn(async move { connector.run(tunnel, origin, shutdown).await });
    TunnelRun {
        task,
        shutdown: shutdown_tx,
    }
}

#[derive(Debug)]
struct Observed {
    status: u16,
    body: String,
}

async fn poll_public(
    run: &TunnelRun,
    hostname: &str,
    path: &str,
    expected: &str,
) -> Result<Observed, String> {
    let url = format!("https://{hostname}{path}");
    let deadline = Instant::now() + POLL_TIMEOUT;
    let mut last = Observed {
        status: 0,
        body: String::new(),
    };
    while Instant::now() < deadline {
        if run.task.is_finished() {
            return Err(format!(
                "tunnel run ended before serving the request (hostname {hostname})"
            ));
        }
        match super::http::https_get(&url).await {
            Ok(response) => {
                last.status = response.status;
                last.body = String::from_utf8_lossy(&response.body).into_owned();
                if response.status == 200 && last.body.contains(expected) {
                    return Ok(last);
                }
                tracing::debug!(status = last.status, body = %last.body, "polling tunnel hostname");
            }
            Err(error) => {
                last.status = 0;
                last.body = format!("https get error: {error}");
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    Err(format!(
        "public hostname never served the expected response within {POLL_TIMEOUT:?} \
         (last status {}, body {:?})",
        last.status, last.body
    ))
}

/// Sends shutdown and waits for the connector task (including its transport
/// unregister, drain, and library-owned task cleanup) within `SHUTDOWN_TIMEOUT`.
async fn shutdown_bounded(mut run: TunnelRun) -> Result<(), String> {
    let _ = run.shutdown.send(());
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut run.task).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(format!("tunnel run failed during shutdown: {error}")),
        Ok(Err(error)) => Err(format!("tunnel run task panicked: {error}")),
        Err(_) => {
            run.task.abort();
            let _ = run.task.await;
            Err(format!(
                "tunnel did not shut down within {SHUTDOWN_TIMEOUT:?}"
            ))
        }
    }
}

#[cfg(feature = "named-tunnel")]
async fn shutdown_after_error(run: TunnelRun, original: String) -> String {
    if let Err(shutdown_error) = shutdown_bounded(run).await {
        tracing::warn!("shutdown also failed after test error: {shutdown_error}");
    }
    original
}

#[cfg(feature = "quick-tunnel")]
enum QuickAttempt<T = ()> {
    Success(T),
    StaleRetry(String),
}

#[cfg(feature = "quick-tunnel")]
async fn retry_on_stale_cached<T, F, ClientFuture>(mut attempt: F) -> Result<T, String>
where
    F: FnMut() -> ClientFuture,
    ClientFuture: std::future::Future<Output = Result<QuickAttempt<T>, String>>,
{
    match attempt().await {
        Ok(QuickAttempt::Success(value)) => Ok(value),
        Ok(QuickAttempt::StaleRetry(first)) => match attempt().await {
            Ok(QuickAttempt::Success(value)) => Ok(value),
            Ok(QuickAttempt::StaleRetry(second)) => Err(format!(
                "cached quick tunnel failed ({first}); replacement tunnel failed too ({second})"
            )),
            Err(second) => Err(format!(
                "cached quick tunnel failed ({first}); replacement tunnel failed ({second})"
            )),
        },
        Err(error) => Err(error),
    }
}

#[cfg(feature = "quick-tunnel")]
fn finish_quick_attempt<T>(
    result: Result<T, String>,
    shutdown: Result<(), String>,
    cached: bool,
    hostname: &str,
) -> Result<QuickAttempt<T>, String> {
    match (result, shutdown) {
        (Ok(value), Ok(())) => Ok(QuickAttempt::Success(value)),
        (Err(error), Ok(())) if cached => {
            tracing::warn!(%hostname, "cached quick tunnel failed: {error}; one fresh tunnel will be created");
            super::state::invalidate_quick();
            Ok(QuickAttempt::StaleRetry(error))
        }
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

#[cfg(feature = "quick-tunnel")]
async fn attempt_quick_http(
    transport: Transport,
    label: &'static str,
    path: &'static str,
) -> Result<QuickAttempt, String> {
    let session = quick_tunnel().await;
    let hostname = session.tunnel.hostname.clone();
    let handler = PathEchoOrigin::new(label);
    let run = start(
        Tunnel::quick(session.tunnel.clone()),
        Origin::http(handler.clone()),
        transport,
        None,
    );
    let expected = format!("{label}:{path}");
    let polled = poll_public(&run, &hostname, path, &expected).await;
    let served = handler.served();
    let shutdown = shutdown_bounded(run).await;
    match finish_quick_attempt(polled, shutdown, session.cached, &hostname)? {
        QuickAttempt::Success(observed) => {
            assert_eq!(
                observed.body, expected,
                "origin response should echo the request path"
            );
            assert!(served >= 1, "the origin handler was never invoked");
            tracing::info!(%hostname, status = observed.status, "quick tunnel served the origin response");
            Ok(QuickAttempt::Success(()))
        }
        QuickAttempt::StaleRetry(error) => Ok(QuickAttempt::StaleRetry(error)),
    }
}

#[cfg(feature = "quick-tunnel")]
pub async fn quick_http_live_test(
    transport: Transport,
    label: &'static str,
    path: &'static str,
) -> Result<(), String> {
    retry_on_stale_cached(|| attempt_quick_http(transport, label, path)).await
}

#[cfg(all(feature = "quick-tunnel", quic_quinn))]
async fn attempt_quick_websocket(
    transport: Transport,
    label: &'static str,
) -> Result<QuickAttempt, String> {
    let session = quick_tunnel().await;
    let hostname = session.tunnel.hostname.clone();
    let run = start(
        Tunnel::quick(session.tunnel.clone()),
        Origin::http(PathEchoOrigin::new(label)).with_websocket(WebSocketEchoOrigin),
        transport,
        None,
    );
    let websocket_result = super::websocket::websocket_echo_round_trip(&hostname, "/ws").await;
    let shutdown = shutdown_bounded(run).await;
    let outcome = finish_quick_attempt(websocket_result, shutdown, session.cached, &hostname)?;
    if matches!(outcome, QuickAttempt::Success(())) {
        tracing::info!(%hostname, "quick tunnel served a websocket echo");
    }
    Ok(outcome)
}

#[cfg(all(feature = "quick-tunnel", quic_quinn))]
pub async fn quick_websocket_live_test(
    transport: Transport,
    label: &'static str,
) -> Result<(), String> {
    retry_on_stale_cached(|| attempt_quick_websocket(transport, label)).await
}

#[cfg(feature = "named-tunnel")]
struct RemoteHostnames {
    names: Arc<Mutex<Vec<String>>>,
    services: Arc<Mutex<Vec<String>>>,
}

#[cfg(feature = "named-tunnel")]
impl RemoteHostnames {
    fn new() -> Self {
        Self {
            names: Arc::new(Mutex::new(Vec::new())),
            services: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[cfg(quic_quinn)]
    fn services(&self) -> Vec<String> {
        self.services
            .lock()
            .expect("service collector lock")
            .clone()
    }

    #[cfg(quic_quinn)]
    fn tcp_route(&self) -> Option<(String, String)> {
        let names = self.names.lock().expect("hostname collector lock");
        let services = self.services.lock().expect("service collector lock");
        names
            .iter()
            .zip(services.iter())
            .find(|(_, service)| service.starts_with("tcp://"))
            .map(|(name, service)| (name.clone(), service.clone()))
    }

    fn callback(&self) -> Arc<dyn Fn(RemoteConfiguration) + Send + Sync> {
        let names = self.names.clone();
        let services = self.services.clone();
        Arc::new(move |configuration: RemoteConfiguration| {
            let mut names = names.lock().expect("hostname collector lock");
            names.extend(configuration.hostnames);
            let mut services = services.lock().expect("service collector lock");
            services.extend(configuration.services);
        })
    }

    async fn first_hostname(&self, run: &TunnelRun) -> Result<String, String> {
        let deadline = Instant::now() + CONFIGURATION_WAIT;
        loop {
            {
                let names = self.names.lock().expect("hostname collector lock");
                if let Some(hostname) = names.iter().find(|name| !name.is_empty()) {
                    return Ok(hostname.clone());
                }
            }
            if run.task.is_finished() {
                return Err(
                    "tunnel run ended before the edge pushed a remote configuration".to_string(),
                );
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "no routed hostname arrived within {CONFIGURATION_WAIT:?}; the tunnel must be \
                     remotely managed with an ingress route, or the edge rejected the \
                     registration (verify that NAMED_TUNNEL_TOKEN belongs to a live tunnel \
                     the account owns)"
                ));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(feature = "named-tunnel")]
fn named_tunnel_loaded() -> Result<NamedTunnel, String> {
    let token_tunnel = super::state::named_tunnel_from_token();
    let path = super::state::write_named_credentials(&token_tunnel);
    let loaded = NamedTunnel::from_credentials_file(&path)
        .map_err(|error| format!("normalized credentials file failed to load: {error}"))?;
    assert_eq!(
        loaded.tunnel_identifier_bytes().unwrap(),
        token_tunnel.tunnel_identifier_bytes().unwrap(),
        "file-loader tunnel must match the token tunnel"
    );
    Ok(loaded)
}

#[cfg(feature = "named-tunnel")]
fn named_session() -> StateLock {
    StateLock::acquire().expect("acquire live state lock")
}

#[cfg(feature = "named-tunnel")]
pub async fn named_http_live_test(transport: Transport, label: &'static str) -> Result<(), String> {
    let _lock = named_session();
    let hostnames = RemoteHostnames::new();
    let handler = PathEchoOrigin::new(label);
    let run = start(
        Tunnel::named(named_tunnel_loaded()?),
        Origin::http(handler.clone()),
        transport,
        Some(hostnames.callback()),
    );
    let hostname = match hostnames.first_hostname(&run).await {
        Ok(hostname) => hostname,
        Err(error) => return Err(shutdown_after_error(run, error).await),
    };
    let path = "/named";
    let expected = format!("{label}:{path}");
    let polled = poll_public(&run, &hostname, path, &expected).await;
    let served = handler.served();
    let shutdown = shutdown_bounded(run).await;
    match (polled, shutdown) {
        (Ok(observed), Ok(())) => {
            assert_eq!(
                observed.body, expected,
                "origin response should echo the request path"
            );
            assert!(served >= 1, "the origin handler was never invoked");
            tracing::info!(%hostname, status = observed.status, "named tunnel served the origin response");
            Ok(())
        }
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

#[cfg(all(feature = "named-tunnel", quic_quinn))]
pub async fn named_websocket_live_test(
    transport: Transport,
    label: &'static str,
) -> Result<(), String> {
    let _lock = named_session();
    let hostnames = RemoteHostnames::new();
    let run = start(
        Tunnel::named(named_tunnel_loaded()?),
        Origin::http(PathEchoOrigin::new(label)).with_websocket(WebSocketEchoOrigin),
        transport,
        Some(hostnames.callback()),
    );
    let hostname = match hostnames.first_hostname(&run).await {
        Ok(hostname) => hostname,
        Err(error) => return Err(shutdown_after_error(run, error).await),
    };
    let websocket_result = super::websocket::websocket_echo_round_trip(&hostname, "/ws").await;
    let shutdown = shutdown_bounded(run).await;
    match (websocket_result, shutdown) {
        (Ok(()), Ok(())) => {
            tracing::info!(%hostname, "named tunnel served a websocket echo");
            Ok(())
        }
        (Err(error), _) => Err(format!(
            "{error} (the routed hostname {hostname} must serve websockets; configure a \
             websocket-capable route for this tunnel)"
        )),
        (Ok(_), Err(error)) => Err(error),
    }
}

/// Cloudflare exposes a tunnel's `tcp://` ingress route as a WebSocket
/// connection, so the run carries a WebSocket origin handler and the client
/// speaks WebSocket frames that carry raw bytes.
#[cfg(all(feature = "named-tunnel", quic_quinn))]
pub async fn named_tcp_live_test(transport: Transport, label: &'static str) -> Result<(), String> {
    let _lock = named_session();
    let hostnames = RemoteHostnames::new();
    let run = start(
        Tunnel::named(named_tunnel_loaded()?),
        Origin::http(PathEchoOrigin::new(label)).with_websocket(WebSocketEchoOrigin),
        transport,
        Some(hostnames.callback()),
    );
    if let Err(error) = hostnames.first_hostname(&run).await {
        return Err(shutdown_after_error(run, error).await);
    }
    let Some((hostname, service)) = hostnames.tcp_route() else {
        let error = format!(
            "the remote configuration exposes no tcp:// ingress route (services {:?}); \
             configure a tcp route for this tunnel",
            hostnames.services()
        );
        return Err(shutdown_after_error(run, error).await);
    };
    tracing::info!(%hostname, %service, "tcp route discovered from remote configuration");
    let tcp_result = super::websocket::websocket_echo_round_trip(&hostname, "/").await;
    let shutdown = shutdown_bounded(run).await;
    match (tcp_result, shutdown) {
        (Ok(()), Ok(())) => {
            tracing::info!(%hostname, "named tunnel served bytes through the tcp route");
            Ok(())
        }
        (Err(error), _) => Err(format!(
            "{error} (the tcp route {hostname} must accept websocket connections carrying raw \
             tcp bytes)"
        )),
        (Ok(_), Err(error)) => Err(error),
    }
}
