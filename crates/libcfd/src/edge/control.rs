//! Control stream handling: registration, configuration push, unregister.

use std::time::Duration;

use futures_util::AsyncWriteExt;
use libcfd_rpc::AsyncStream;
use libcfd_rpc::tunnel::{
    ClientInformation, ConnectionOptions, ConnectionResponse, TunnelAuthentication, TunnelClient,
};

#[cfg(quic_any)]
use crate::edge::transport::quic::{QuicConnection, QuicStream};
use crate::error::{Error, Result};
use crate::tunnel::Tunnel;

/// The duplicate-connection marker the edge returns, mirroring
/// cloudflared's `DuplicateConnectionError`.
pub(crate) const DUPLICATE_CONNECTION_CAUSE: &str = "EDUPCONN";

/// Bound for a single registration RPC exchange, matching cloudflared's
/// default `--rpc-timeout` of 5 seconds.
pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Default feature list advertised at registration, matching
/// cloudflared's `features/defaultFeatures`.
const DEFAULT_FEATURES: &[&str] = &[
    "allow_remote_config",
    "serialized_headers",
    "support_datagram_v2",
    "support_quic_eof",
    "management_logs",
];

/// Options that go into `ConnectionOptions` at registration.
#[derive(Debug, Clone)]
pub(crate) struct RegistrationOptions {
    pub features: Vec<String>,
    pub number_previous_attempts: u8,
    pub conn_index: u8,
    pub origin_local_ip: Vec<u8>,
}

impl Default for RegistrationOptions {
    fn default() -> Self {
        Self {
            features: DEFAULT_FEATURES
                .iter()
                .map(|feature| (*feature).to_string())
                .collect(),
            number_previous_attempts: 0,
            conn_index: 0,
            origin_local_ip: Vec::new(),
        }
    }
}

fn build_connection_options(options: &RegistrationOptions) -> ConnectionOptions {
    ConnectionOptions {
        client: ClientInformation {
            // Cloudflared keeps one connector UUID per process and reuses it for every new connection.
            client_identifier: connector_client_identifier().to_vec(),
            features: options.features.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            architecture: format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
        },
        origin_local_ip: options.origin_local_ip.clone(),
        replace_existing: false,
        compression_quality: 0,
        number_previous_attempts: options.number_previous_attempts,
    }
}

fn connector_client_identifier() -> &'static [u8; 16] {
    static CLIENT_IDENTIFIER: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
    CLIENT_IDENTIFIER.get_or_init(|| {
        let mut identifier = [0u8; 16];
        let _ = getrandom::fill(&mut identifier);
        identifier
    })
}

/// Returns the raw 4-byte IPv4 or 16-byte IPv6 address sent as `originLocalIp`
/// (cloudflared uses the local address for HTTP/2 and the edge address for QUIC).
pub(crate) fn socket_ip_bytes(address: &std::net::SocketAddr) -> Vec<u8> {
    match address.ip() {
        std::net::IpAddr::V4(ip) => ip.octets().to_vec(),
        std::net::IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

/// Registers the tunnel with the edge on an open control stream and pushes
/// the local configuration when the tunnel is not remotely managed.
///
/// Returns the registration details and the still-open client so the caller
/// can unregister later.
#[cfg(quic_any)]
pub(crate) async fn register(
    connection: &QuicConnection,
    tunnel: &Tunnel,
    options: &RegistrationOptions,
    configuration_json: &[u8],
) -> Result<(
    libcfd_rpc::tunnel::ConnectionDetails,
    TunnelClient<QuicStream>,
)> {
    let stream = connection.open_control_stream().await?;
    register_on_stream(stream, tunnel, options, configuration_json).await
}

/// Registers the tunnel over any control stream (QUIC stream 0 or the HTTP/2
/// control-stream request body).
pub(crate) async fn register_on_stream<S: AsyncStream + Unpin>(
    stream: S,
    tunnel: &Tunnel,
    options: &RegistrationOptions,
    configuration_json: &[u8],
) -> Result<(libcfd_rpc::tunnel::ConnectionDetails, TunnelClient<S>)> {
    let rpc = libcfd_rpc::RpcClient::new(stream);
    let mut client = TunnelClient::new(rpc);
    client.bootstrap().await?;

    let tunnel_identifier = tunnel.tunnel_identifier_bytes()?;
    let authentication = TunnelAuthentication {
        account_tag: tunnel.account_tag().to_string(),
        tunnel_secret: tunnel.tunnel_secret().to_vec(),
    };
    let conn_options = build_connection_options(options);
    let response = client
        .register_connection(
            authentication,
            &tunnel_identifier,
            options.conn_index,
            &conn_options,
        )
        .await?;

    let details = match response {
        ConnectionResponse::Details(details) => details,
        ConnectionResponse::Error(error) => {
            close_and_finish(client.into_inner()).await;
            if error.cause == DUPLICATE_CONNECTION_CAUSE {
                return Err(Error::duplicate_connection(error.cause));
            }
            return Err(Error::registration(error.into()));
        }
    };

    if options.conn_index == 0
        && !details.tunnel_is_remotely_managed
        && let Err(error) = client.update_local_configuration(configuration_json).await
    {
        tracing::debug!("unable to push local configuration: {error}");
    }

    Ok((details, client))
}

/// Releases the bootstrapped capability and then finishes the stream, so the
/// release frame is delivered instead of being discarded by a reset on drop.
async fn close_and_finish<S: AsyncStream + Unpin>(rpc: libcfd_rpc::RpcClient<S>) {
    match rpc.close().await {
        Ok(mut stream) => {
            if let Err(error) = stream.close().await {
                tracing::debug!("unable to finish control stream: {error}");
            }
        }
        Err(error) => tracing::debug!("unable to release control capability: {error}"),
    }
}

/// Unregisters the connection gracefully, bounded by the grace period so a
/// dead edge cannot hang shutdown (cloudflared uses the same bound).
pub(crate) async fn unregister<S: AsyncStream + Unpin>(
    client: TunnelClient<S>,
    grace_period: Duration,
) -> Result<()> {
    let result = tokio::time::timeout(grace_period, async {
        let mut client = client;
        match client.unregister_connection().await {
            Ok(()) => {}
            Err(error) => tracing::debug!("unregister failed: {error}"),
        }
        close_and_finish(client.into_inner()).await;
    })
    .await;
    match result {
        Ok(()) => Ok(()),
        Err(_) => {
            tracing::debug!("unregister timed out after {grace_period:?}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    use futures_io::{AsyncRead, AsyncWrite};

    use super::*;

    /// A stream whose peer has gone away: reads end immediately, writes are
    /// accepted, and finishing the write side is recorded.
    struct ClosedPeer {
        finished: Arc<AtomicBool>,
    }

    impl AsyncRead for ClosedPeer {
        fn poll_read(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            _buffer: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(0))
        }
    }

    impl AsyncWrite for ClosedPeer {
        fn poll_write(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buffer.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.finished.store(true, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn unregister_finishes_the_control_stream() {
        let finished = Arc::new(AtomicBool::new(false));
        let stream = ClosedPeer {
            finished: finished.clone(),
        };
        let client = TunnelClient::new(libcfd_rpc::RpcClient::new(stream));
        unregister(client, Duration::from_secs(1)).await.unwrap();
        assert!(finished.load(Ordering::SeqCst));
    }

    #[cfg(feature = "named-tunnel")]
    #[tokio::test]
    async fn register_on_stream_passes_conn_index_and_gates_local_configuration() {
        use capnp::traits::ImbueMut;
        use libcfd_rpc::{rpc_capnp, tunnelrpc_capnp};
        use tokio_util::compat::TokioAsyncReadCompatExt as _;

        fn build_bootstrap_return(answer_id: u32) -> Vec<u8> {
            let mut message = capnp::message::Builder::new_default();
            let mut capability_table: capnp::private::layout::CapTable = Vec::new();
            let mut root = message.init_root::<rpc_capnp::message::Builder>();
            root.imbue_mut(&mut capability_table);
            let mut ret = root.init_return();
            ret.set_answer_id(answer_id);
            ret.set_release_param_caps(false);
            let mut results = ret.init_results();
            let mut content = results.reborrow().init_content();
            content.set_as_capability(Box::new(DummyCap));
            let mut cap_table = results.init_cap_table(1);
            cap_table.reborrow().get(0).set_sender_hosted(0);
            capnp::serialize::write_message_to_words(&message)
        }

        #[derive(Clone)]
        struct DummyCap;
        impl capnp::private::capability::ClientHook for DummyCap {
            fn add_ref(&self) -> Box<dyn capnp::private::capability::ClientHook> {
                Box::new(DummyCap)
            }
            fn new_call(
                &self,
                _: u64,
                _: u16,
                _: Option<capnp::MessageSize>,
            ) -> capnp::capability::Request<capnp::any_pointer::Owned, capnp::any_pointer::Owned>
            {
                unimplemented!()
            }
            fn call(
                &self,
                _: u64,
                _: u16,
                _: Box<dyn capnp::private::capability::ParamsHook>,
                _: Box<dyn capnp::private::capability::ResultsHook>,
            ) -> capnp::capability::Promise<(), capnp::Error> {
                unimplemented!()
            }
            fn get_brand(&self) -> usize {
                0
            }
            fn get_ptr(&self) -> usize {
                0
            }
            fn get_resolved(&self) -> Option<Box<dyn capnp::private::capability::ClientHook>> {
                None
            }
            fn when_more_resolved(
                &self,
            ) -> Option<
                capnp::capability::Promise<
                    Box<dyn capnp::private::capability::ClientHook>,
                    capnp::Error,
                >,
            > {
                None
            }
            fn when_resolved(&self) -> capnp::capability::Promise<(), capnp::Error> {
                capnp::capability::Promise::ok(())
            }
        }

        fn build_register_ok_return(answer_id: u32) -> Vec<u8> {
            let mut message = capnp::message::Builder::new_default();
            let root = message.init_root::<rpc_capnp::message::Builder>();
            let mut ret = root.init_return();
            ret.set_answer_id(answer_id);
            ret.set_release_param_caps(false);
            let mut results = ret.init_results();
            let mut reg = results
                .reborrow()
                .init_content()
                .init_as::<tunnelrpc_capnp::registration_server::register_connection_results::Builder>();
            let mut details = reg
                .reborrow()
                .init_result()
                .init_result()
                .init_connection_details();
            details.set_uuid(&[1u8; 16]);
            details.set_location_name("lhr");
            details.set_tunnel_is_remotely_managed(false);
            results.reborrow().init_cap_table(0);
            capnp::serialize::write_message_to_words(&message)
        }

        fn build_empty_return(answer_id: u32) -> Vec<u8> {
            let mut message = capnp::message::Builder::new_default();
            let root = message.init_root::<rpc_capnp::message::Builder>();
            let mut ret = root.init_return();
            ret.set_answer_id(answer_id);
            ret.set_release_param_caps(false);
            ret.init_results().init_cap_table(0);
            capnp::serialize::write_message_to_words(&message)
        }

        async fn run_case(conn_index: u8) -> (Option<u8>, bool) {
            let (client_half, server_half) = tokio::io::duplex(65536);
            let client_stream = client_half.compat();
            let mut server_stream = server_half.compat();

            let token_payload = serde_json::json!({
                "a": "account-tag",
                "t": "01020304-0506-0708-090a-0b0c0d0e0f10",
                "s": "AQIDBAUGBwgJCgsMDQ4PEA=="
            });
            let encoded = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                token_payload.to_string(),
            );
            let tunnel = Tunnel::Named(crate::NamedTunnel::from_token(&encoded).unwrap());

            let server_task = tokio::spawn(async move {
                let mut seen_conn_index = None;
                let mut saw_update_local_config = false;
                while let Ok(reader) = libcfd_rpc::io::read_message(&mut server_stream).await {
                    let reply = {
                        let root = reader.get_root::<rpc_capnp::message::Reader>().unwrap();
                        match root.which().unwrap() {
                            rpc_capnp::message::Bootstrap(bootstrap) => {
                                let question_id = bootstrap.unwrap().get_question_id();
                                Some(build_bootstrap_return(question_id))
                            }
                            rpc_capnp::message::Call(call) => {
                                let call = call.unwrap();
                                let question_id = call.get_question_id();
                                let method_id = call.get_method_id();
                                if method_id == 0 {
                                    let params = call
                                        .get_params()
                                        .unwrap()
                                        .get_content()
                                        .get_as::<tunnelrpc_capnp::registration_server::register_connection_params::Reader>()
                                        .unwrap();
                                    seen_conn_index = Some(params.get_conn_index());
                                    Some(build_register_ok_return(question_id))
                                } else {
                                    saw_update_local_config = true;
                                    Some(build_empty_return(question_id))
                                }
                            }
                            _ => None,
                        }
                    };
                    if let Some(bytes) = reply {
                        libcfd_rpc::io::write_raw(&mut server_stream, &bytes)
                            .await
                            .unwrap();
                    }
                }
                (seen_conn_index, saw_update_local_config)
            });

            let options = RegistrationOptions {
                conn_index,
                ..Default::default()
            };
            let (_details, client) = register_on_stream(client_stream, &tunnel, &options, b"{}")
                .await
                .unwrap();
            drop(client);
            server_task.await.unwrap()
        }

        assert_eq!(run_case(0).await, (Some(0), true));
        assert_eq!(run_case(2).await, (Some(2), false));
    }
}
