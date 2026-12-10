use crate::error::Result;
use crate::rpc::RpcClient;
use crate::tunnelrpc_capnp;

/// The 64-bit interface id of the edge's `RegistrationServer`.
pub const REGISTRATION_SERVER_INTERFACE_ID: u64 = 0xf716_95ec_7fe8_5497;
/// Method id of `registerConnection`.
pub const METHOD_REGISTER_CONNECTION: u16 = 0;
/// Method id of `unregisterConnection`.
pub const METHOD_UNREGISTER_CONNECTION: u16 = 1;
/// Method id of `updateLocalConfiguration`.
pub const METHOD_UPDATE_LOCAL_CONFIGURATION: u16 = 2;

/// Connector identity sent as `ConnectionOptions.client`.
#[derive(Debug, Clone, Default)]
pub struct ClientInformation {
    /// 16-byte connector UUID.
    pub client_identifier: Vec<u8>,
    /// Feature flags advertised to the edge (for example, `serialized_headers`).
    pub features: Vec<String>,
    /// Client version string (for example, `"0.4.0"`).
    pub version: String,
    /// Operating system and architecture string (for example, `"linux/x86_64"`).
    pub architecture: String,
}

/// Parameters sent with `registerConnection`.
#[derive(Debug, Clone, Default)]
pub struct ConnectionOptions {
    /// Connector identity advertised to the edge.
    pub client: ClientInformation,
    /// Raw IPv4 (4-byte) or IPv6 (16-byte) bytes sent as `originLocalIp`.
    pub origin_local_ip: Vec<u8>,
    /// Whether to replace an existing connection for the same tunnel.
    pub replace_existing: bool,
    /// Compression quality (0 disables compression).
    pub compression_quality: u8,
    /// Number of prior connection attempts made by this process.
    pub number_previous_attempts: u8,
}

/// Credentials proving ownership of the tunnel.
#[derive(Clone, Default)]
pub struct TunnelAuthentication {
    /// The account tag that owns the tunnel.
    pub account_tag: String,
    /// The tunnel secret (sensitive opaque bytes), redacted in `Debug`.
    pub tunnel_secret: Vec<u8>,
}

impl std::fmt::Debug for TunnelAuthentication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TunnelAuthentication")
            .field("account_tag", &self.account_tag)
            .field("tunnel_secret", &"[REDACTED]")
            .finish()
    }
}

/// A rejected registration.
#[derive(Debug, Clone)]
pub struct ConnectionError {
    /// The edge's error cause string.
    pub cause: String,
    /// Nanoseconds to wait before retrying.
    pub retry_after: i64,
    /// Whether the edge considers the failure retryable.
    pub should_retry: bool,
}

/// A successful registration.
#[derive(Debug, Clone)]
pub struct ConnectionDetails {
    /// Per-connection UUID (16 bytes).
    pub uuid: Vec<u8>,
    /// Airport code of the edge colo.
    pub location_name: String,
    /// Whether the tunnel is configured remotely by the edge.
    pub tunnel_is_remotely_managed: bool,
}

/// Outcome of a `registerConnection` RPC call.
#[derive(Debug, Clone)]
pub enum ConnectionResponse {
    /// Registration was rejected by the edge.
    Error(ConnectionError),
    /// Registration succeeded.
    Details(ConnectionDetails),
}

/// A typed client for the tunnel registration interface.
///
/// Wraps an [`RpcClient`] and exposes only plain Rust types so the caller
/// never touches Cap'n Proto directly.
pub struct TunnelClient<S> {
    rpc: RpcClient<S>,
}

impl<S: crate::io::AsyncStream + Unpin> TunnelClient<S> {
    /// Wraps an [`RpcClient`] as a typed registration client.
    pub fn new(rpc: RpcClient<S>) -> Self {
        Self { rpc }
    }

    /// Bootstraps the edge's registration interface.
    pub async fn bootstrap(&mut self) -> Result<()> {
        self.rpc.bootstrap().await.map(|_| ())
    }

    /// Calls `registerConnection` with the tunnel credentials and options.
    pub async fn register_connection(
        &mut self,
        authentication: TunnelAuthentication,
        tunnel_identifier: &[u8],
        connection_index: u8,
        options: &ConnectionOptions,
    ) -> Result<ConnectionResponse> {
        let tunnel_identifier = tunnel_identifier.to_vec();
        let options = options.clone();
        self.rpc
            .call(
                0,
                REGISTRATION_SERVER_INTERFACE_ID,
                METHOD_REGISTER_CONNECTION,
                |payload| {
                    let mut parameters = payload
                        .reborrow()
                        .init_content()
                        .init_as::<tunnelrpc_capnp::registration_server::register_connection_params::Builder>();
                    {
                        let mut authentication_builder = parameters.reborrow().init_auth();
                        authentication_builder.set_account_tag(&authentication.account_tag);
                        authentication_builder.set_tunnel_secret(&authentication.tunnel_secret);
                    }
                    parameters.set_tunnel_id(&tunnel_identifier);
                    parameters.set_conn_index(connection_index);
                    {
                        let mut options_builder = parameters.reborrow().init_options();
                        let mut client_builder = options_builder.reborrow().init_client();
                        client_builder.set_client_id(&options.client.client_identifier);
                        let mut features = client_builder
                            .reborrow()
                            .init_features(options.client.features.len() as u32);
                        for (index, feature) in options.client.features.iter().enumerate() {
                            features.set(index as u32, feature);
                        }
                        client_builder.set_version(&options.client.version);
                        client_builder.set_arch(&options.client.architecture);
                        options_builder.set_origin_local_ip(&options.origin_local_ip);
                        options_builder.set_replace_existing(options.replace_existing);
                        options_builder.set_compression_quality(options.compression_quality);
                        options_builder.set_num_previous_attempts(options.number_previous_attempts);
                    }
                    payload.reborrow().init_cap_table(0);
                    Ok(())
                },
                |results| {
                    let results_reader = results
                        .reborrow()
                        .get_content()
                        .get_as::<tunnelrpc_capnp::registration_server::register_connection_results::Reader<'_>>()?;
                    let connection_response = results_reader.reborrow().get_result()?;
                    match connection_response.reborrow().get_result().which()? {
                        tunnelrpc_capnp::connection_response::result::Error(error) => {
                            let error = error?;
                            Ok(ConnectionResponse::Error(ConnectionError {
                                cause: error.get_cause()?.to_str()?.to_string(),
                                retry_after: error.get_retry_after(),
                                should_retry: error.get_should_retry(),
                            }))
                        }
                        tunnelrpc_capnp::connection_response::result::ConnectionDetails(details) => {
                            let details = details?;
                            Ok(ConnectionResponse::Details(ConnectionDetails {
                                uuid: details.get_uuid()?.to_vec(),
                                location_name: details.get_location_name()?.to_str()?.to_string(),
                                tunnel_is_remotely_managed: details
                                    .get_tunnel_is_remotely_managed(),
                            }))
                        }
                    }
                },
            )
            .await
    }

    /// Tells the edge to stop routing traffic to this connection via `unregisterConnection`.
    pub async fn unregister_connection(&mut self) -> Result<()> {
        self.rpc
            .call(
                0,
                REGISTRATION_SERVER_INTERFACE_ID,
                METHOD_UNREGISTER_CONNECTION,
                |payload| {
                    payload
                        .reborrow()
                        .init_content()
                        .init_as::<tunnelrpc_capnp::registration_server::unregister_connection_params::Builder>();
                    payload.reborrow().init_cap_table(0);
                    Ok(())
                },
                |_results| Ok(()),
            )
            .await
    }

    /// Pushes local configuration to the edge via `updateLocalConfiguration`
    /// for locally managed tunnels.
    pub async fn update_local_configuration(&mut self, configuration: &[u8]) -> Result<()> {
        let configuration = configuration.to_vec();
        self.rpc
            .call(
                0,
                REGISTRATION_SERVER_INTERFACE_ID,
                METHOD_UPDATE_LOCAL_CONFIGURATION,
                |payload| {
                    let mut parameters = payload
                        .reborrow()
                        .init_content()
                        .init_as::<tunnelrpc_capnp::registration_server::update_local_configuration_params::Builder>();
                    parameters.set_config(&configuration);
                    payload.reborrow().init_cap_table(0);
                    Ok(())
                },
                |_results| Ok(()),
            )
            .await
    }

    /// Returns the underlying [`RpcClient`] without releasing the
    /// registration capability.
    pub fn into_inner(self) -> RpcClient<S> {
        self.rpc
    }

    /// Releases the registration capability and returns the underlying
    /// stream, mirroring capnp-go's client `Close()`.
    pub async fn close(self) -> Result<S> {
        self.rpc.close().await
    }
}

impl ConnectionResponse {
    /// Converts the response into a typed result, mapping `should_retry` to
    /// [`RegistrationFailure`] so callers do not have to parse error strings.
    pub fn into_result(self) -> std::result::Result<ConnectionDetails, RegistrationFailure> {
        match self {
            Self::Details(details) => Ok(details),
            Self::Error(error) => Err(RegistrationFailure::from(error)),
        }
    }
}

/// A typed registration failure, split by retryability.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RegistrationFailure {
    /// The edge asked us to retry after a delay.
    Retryable {
        /// The edge's cause string.
        cause: String,
        /// Nanoseconds to wait before retrying.
        retry_after: i64,
    },
    /// The edge will keep rejecting this tunnel; retrying is pointless.
    Permanent(String),
}

impl From<ConnectionError> for RegistrationFailure {
    fn from(error: ConnectionError) -> Self {
        if error.should_retry {
            Self::Retryable {
                cause: error.cause,
                retry_after: error.retry_after,
            }
        } else {
            Self::Permanent(error.cause)
        }
    }
}

impl std::fmt::Display for RegistrationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable { cause, retry_after } => {
                write!(
                    formatter,
                    "retryable registration failure ({cause}, retry after {retry_after}ns)"
                )
            }
            Self::Permanent(cause) => write!(formatter, "permanent registration failure: {cause}"),
        }
    }
}

impl std::error::Error for RegistrationFailure {}
