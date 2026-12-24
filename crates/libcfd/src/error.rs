use thiserror::Error;

/// Top-level error wrapping `tunnel::Error`, `edge::Error`, and
/// [`origin::Error`](crate::origin::Error).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// Tunnel identity or quick tunnel HTTP API failure.
    #[cfg(any_tunnel)]
    #[error(transparent)]
    Tunnel(#[from] crate::tunnel::Error),
    /// Edge discovery, connection, registration, or serving failure.
    #[cfg(edge_connection)]
    #[error(transparent)]
    Edge(#[from] crate::edge::Error),
    /// Origin handler or byte stream failure.
    #[error(transparent)]
    Origin(#[from] crate::origin::Error),
}

/// I/O failures in the edge path surface as `Error::Edge(edge::Error::Io)`.
#[cfg(edge_connection)]
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Edge(error.into())
    }
}

/// RPC failures on the control stream surface as
/// `Error::Edge(edge::Error::Control)`.
#[cfg(edge_connection)]
impl From<libcfd_rpc::RpcError> for Error {
    fn from(error: libcfd_rpc::RpcError) -> Self {
        Self::Edge(error.into())
    }
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Whether retrying this error is pointless (the edge will keep
    /// rejecting the tunnel), mirroring cloudflared's permanent-vs-retryable
    /// registration split.
    #[cfg(edge_connection)]
    pub(crate) fn is_permanent(&self) -> bool {
        matches!(
            self,
            Error::Edge(crate::edge::Error::Registration(
                libcfd_rpc::tunnel::RegistrationFailure::Permanent(_)
            ))
        )
    }

    /// Whether the edge rejected the registration as unauthorized. It also
    /// does so for a new tunnel whose credentials have not reached it yet,
    /// which is why cloudflared keeps retrying these rejections.
    #[cfg(edge_connection)]
    pub(crate) fn is_unauthorized(&self) -> bool {
        matches!(
            self,
            Error::Edge(crate::edge::Error::Registration(
                libcfd_rpc::tunnel::RegistrationFailure::Permanent(cause)
            )) if cause.contains("Unauthorized")
        )
    }

    #[cfg(feature = "quick-tunnel")]
    pub(crate) fn quick_tunnel_api(message: impl Into<String>) -> Self {
        Self::Tunnel(crate::tunnel::Error::QuickTunnelApi(message.into()))
    }

    #[cfg(feature = "quick-tunnel")]
    pub(crate) fn quick_tunnel_response(message: impl Into<String>) -> Self {
        Self::Tunnel(crate::tunnel::Error::QuickTunnelResponse(message.into()))
    }

    #[cfg(feature = "quick-tunnel")]
    pub(crate) fn quick_tunnel_request(error: std::io::Error) -> Self {
        Self::Tunnel(crate::tunnel::Error::QuickTunnelRequest(error))
    }

    #[cfg(feature = "named-tunnel")]
    pub(crate) fn named_tunnel_credentials(message: impl Into<String>) -> Self {
        Self::Tunnel(crate::tunnel::Error::NamedTunnelCredentials(message.into()))
    }

    #[cfg(any_tunnel)]
    pub(crate) fn invalid_tunnel_identifier(message: impl Into<String>) -> Self {
        Self::Tunnel(crate::tunnel::Error::InvalidTunnelIdentifier(
            message.into(),
        ))
    }

    #[cfg(edge_connection)]
    pub(crate) fn edge_discovery(message: impl Into<String>) -> Self {
        Self::Edge(crate::edge::Error::EdgeDiscovery(message.into()))
    }

    #[cfg(quic_any)]
    pub(crate) fn quic(message: impl Into<String>) -> Self {
        Self::Edge(crate::edge::Error::Quic(message.into()))
    }

    #[cfg(all(quic_any, quic_quiche))]
    pub(crate) fn tls(message: impl Into<String>) -> Self {
        Self::Edge(crate::edge::Error::Tls(message.into()))
    }

    #[cfg(edge_connection)]
    pub(crate) fn registration(failure: libcfd_rpc::tunnel::RegistrationFailure) -> Self {
        Self::Edge(crate::edge::Error::Registration(failure))
    }

    #[cfg(edge_connection)]
    pub(crate) fn duplicate_connection(cause: impl Into<String>) -> Self {
        Self::Edge(crate::edge::Error::DuplicateConnection(cause.into()))
    }

    #[cfg(h2_any)]
    pub(crate) fn h2(message: impl Into<String>) -> Self {
        Self::Edge(crate::edge::Error::H2(message.into()))
    }

    #[cfg(quic_any)]
    pub(crate) fn edge_io(error: std::io::Error) -> Self {
        Self::Edge(crate::edge::Error::Io(error))
    }

    #[cfg(feature = "axum-origin")]
    pub(crate) fn origin_handler(message: impl Into<String>) -> Self {
        Self::Origin(crate::origin::Error::Handler(message.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_public_error_path_is_typed_and_displayable() {
        let mut errors: Vec<Error> = Vec::new();
        #[cfg(feature = "quick-tunnel")]
        errors.extend([
            Error::Tunnel(crate::tunnel::Error::QuickTunnelApi("rate limited".into())),
            Error::Tunnel(crate::tunnel::Error::QuickTunnelStatus {
                status: 429,
                message: "slow down".into(),
            }),
            Error::Tunnel(crate::tunnel::Error::QuickTunnelResponse("bad json".into())),
            Error::Tunnel(crate::tunnel::Error::QuickTunnelRequest(
                std::io::Error::other("dns"),
            )),
        ]);
        #[cfg(feature = "named-tunnel")]
        errors.push(Error::Tunnel(crate::tunnel::Error::NamedTunnelCredentials(
            "missing file".into(),
        )));
        #[cfg(any_tunnel)]
        errors.push(Error::Tunnel(
            crate::tunnel::Error::InvalidTunnelIdentifier("not a uuid".into()),
        ));
        #[cfg(edge_connection)]
        errors.extend([
            Error::Edge(crate::edge::Error::EdgeDiscovery("no srv records".into())),
            Error::Edge(crate::edge::Error::Registration(
                libcfd_rpc::tunnel::RegistrationFailure::Permanent("blocked".into()),
            )),
            Error::Edge(crate::edge::Error::DuplicateConnection("EDUPCONN".into())),
            Error::Edge(crate::edge::Error::Control(libcfd_rpc::RpcError::Eof)),
            Error::Edge(crate::edge::Error::Io(std::io::Error::other("io"))),
        ]);
        #[cfg(quic_any)]
        errors.extend([
            Error::Edge(crate::edge::Error::Quic("handshake failed".into())),
            Error::Edge(crate::edge::Error::Tls("bad certificate".into())),
        ]);
        #[cfg(h2_any)]
        errors.push(Error::Edge(crate::edge::Error::H2(
            "connection reset".into(),
        )));
        errors.extend([
            Error::Origin(crate::origin::Error::Handler("handler failed".into())),
            Error::Origin(crate::origin::Error::Io(std::io::Error::other("io"))),
        ]);
        for error in errors {
            assert!(!error.to_string().is_empty());
        }
    }

    #[cfg(edge_connection)]
    #[test]
    fn registration_failure_classifies_permanent() {
        let retryable = libcfd_rpc::tunnel::RegistrationFailure::Retryable {
            cause: "busy".into(),
            retry_after: 1_000,
        };
        let permanent = libcfd_rpc::tunnel::RegistrationFailure::Permanent("blocked".into());
        assert!(!Error::Edge(crate::edge::Error::Registration(retryable)).is_permanent());
        assert!(Error::Edge(crate::edge::Error::Registration(permanent)).is_permanent());
    }
}
