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

/// The client's connector identity, sent as `ConnectionOptions.client`.
#[derive(Debug, Clone, Default)]
pub struct ClientInformation {
    /// 16-byte connector UUID.
    pub client_identifier: Vec<u8>,
    /// Feature flags the connector advertises (e.g. `serialized_headers`).
    pub features: Vec<String>,
    /// The client version string.
    pub version: String,
    /// The client OS/architecture string.
    pub architecture: String,
}

/// Parameters sent with `registerConnection`.
#[derive(Debug, Clone, Default)]
pub struct ConnectionOptions {
    /// The connector identity advertised to the edge.
    pub client: ClientInformation,
    /// Raw IP bytes of the local edge-facing address.
    pub origin_local_ip: Vec<u8>,
    /// Whether to replace an existing connection for the same tunnel.
    pub replace_existing: bool,
    /// The compression quality to use (0 disables it).
    pub compression_quality: u8,
    /// How many previous connection attempts this process made.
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
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelAuthentication")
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

/// The `ConnectionResponse` union.
#[derive(Debug, Clone)]
pub enum ConnectionResponse {
    /// The edge rejected the registration.
    Error(ConnectionError),
    /// The registration succeeded.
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
                        let mut a = parameters.reborrow().init_auth();
                        a.set_account_tag(&authentication.account_tag);
                        a.set_tunnel_secret(&authentication.tunnel_secret);
                    }
                    parameters.set_tunnel_id(&tunnel_identifier);
                    parameters.set_conn_index(connection_index);
                    {
                        let mut o = parameters.reborrow().init_options();
                        let mut c = o.reborrow().init_client();
                        c.set_client_id(&options.client.client_identifier);
                        let mut features = c
                            .reborrow()
                            .init_features(options.client.features.len() as u32);
                        for (i, f) in options.client.features.iter().enumerate() {
                            features.set(i as u32, f);
                        }
                        c.set_version(&options.client.version);
                        c.set_arch(&options.client.architecture);
                        o.set_origin_local_ip(&options.origin_local_ip);
                        o.set_replace_existing(options.replace_existing);
                        o.set_compression_quality(options.compression_quality);
                        o.set_num_previous_attempts(options.number_previous_attempts);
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
                    match connection_response.reborrow().get_result().which()? {                        tunnelrpc_capnp::connection_response::result::Error(e) => {
                            let e = e?;
                            Ok(ConnectionResponse::Error(ConnectionError {
                                cause: e.get_cause()?.to_str()?.to_string(),
                                retry_after: e.get_retry_after(),
                                should_retry: e.get_should_retry(),
                            }))
                        }
                        tunnelrpc_capnp::connection_response::result::ConnectionDetails(d) => {
                            let d = d?;
                            Ok(ConnectionResponse::Details(ConnectionDetails {
                                uuid: d.get_uuid()?.to_vec(),
                                location_name: d.get_location_name()?.to_str()?.to_string(),
                                tunnel_is_remotely_managed: d
                                    .get_tunnel_is_remotely_managed(),
                            }))
                        }
                    }
                },
            )
            .await
    }

    /// Calls `unregisterConnection` for the current connection.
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

    /// Pushes the local configuration to the edge via
    /// `updateLocalConfiguration` (for locally-managed tunnels).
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

/// Convenience: `ConnectionResponse` with `should_retry` mapped to a typed
/// result so callers can distinguish retryable failures without parsing
/// strings.
impl ConnectionResponse {
    /// Converts the response into a typed registration result.
    pub fn into_result(self) -> std::result::Result<ConnectionDetails, RegistrationFailure> {
        match self {
            Self::Details(d) => Ok(d),
            Self::Error(e) => Err(RegistrationFailure::from(e)),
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
    fn from(e: ConnectionError) -> Self {
        if e.should_retry {
            Self::Retryable {
                cause: e.cause,
                retry_after: e.retry_after,
            }
        } else {
            Self::Permanent(e.cause)
        }
    }
}

impl std::fmt::Display for RegistrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable { cause, retry_after } => {
                write!(
                    f,
                    "retryable registration failure ({cause}, retry after {retry_after}ns)"
                )
            }
            Self::Permanent(cause) => write!(f, "permanent registration failure: {cause}"),
        }
    }
}

impl std::error::Error for RegistrationFailure {}
