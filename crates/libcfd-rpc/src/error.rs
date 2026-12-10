use thiserror::Error;

/// Errors returned by the Cap'n Proto RPC layer.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RpcError {
    /// Stream ended before a full RPC message arrived.
    #[error("rpc stream ended unexpectedly")]
    Eof,
    /// Invalid or malformed Cap'n Proto framing or message content.
    #[error("rpc protocol error: {0}")]
    Protocol(String),
    /// Peer aborted the RPC connection.
    #[error("rpc aborted by peer (type {error_type}): {reason}")]
    Abort {
        /// Abort reason reported by the peer.
        reason: String,
        /// Abort type code reported by the peer.
        error_type: u16,
    },
    /// Peer returned an exception for a call.
    #[error("rpc call failed remotely: {0}")]
    RemoteCall(String),
    /// Underlying stream failed while reading or writing.
    #[error("rpc transport error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<capnp::Error> for RpcError {
    fn from(error: capnp::Error) -> Self {
        Self::Protocol(error.to_string())
    }
}

impl From<capnp::NotInSchema> for RpcError {
    fn from(error: capnp::NotInSchema) -> Self {
        Self::Protocol(format!("value not in schema: {error:?}"))
    }
}

impl From<std::str::Utf8Error> for RpcError {
    fn from(error: std::str::Utf8Error) -> Self {
        Self::Protocol(format!("invalid utf-8 in message: {error}"))
    }
}

pub(crate) type Result<T> = std::result::Result<T, RpcError>;
