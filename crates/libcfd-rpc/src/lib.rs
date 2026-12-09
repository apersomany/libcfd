#![warn(missing_docs)]

//! Cap'n Proto message codecs and a minimal RPC client for [`libcfd`](https://docs.rs/libcfd).
//!
//! Most applications should depend on `libcfd` rather than this crate directly.
//!
//! [`tunnel::TunnelClient`] provides the typed registration API, and
//! [`RpcClient::call`] is the lower-level call boundary. Both run over any
//! [`AsyncStream`] (`futures-io` traits) and return `Send` futures.

/// Server side of the edge's `CloudflaredServer` calls.
pub mod cloudflared;
/// RPC error types.
pub mod error;
/// Cap'n Proto stream framing and message I/O.
pub mod io;
/// QUIC per-stream metadata protocol types and codecs.
pub mod quic;
/// Minimal Cap'n Proto RPC client and message reader.
pub mod rpc;
/// Typed tunnel registration client.
pub mod tunnel;

/// Generated Cap'n Proto bindings for `rpc.capnp`.
pub mod rpc_capnp {
    #![allow(clippy::all)]
    #![allow(unused_imports)]
    #![allow(missing_docs)]
    include!(concat!(env!("OUT_DIR"), "/rpc_capnp.rs"));
}

/// Generated Cap'n Proto bindings for `tunnelrpc.capnp`.
pub mod tunnelrpc_capnp {
    #![allow(clippy::all)]
    #![allow(unused_imports)]
    #![allow(missing_docs)]
    include!(concat!(env!("OUT_DIR"), "/tunnelrpc_capnp.rs"));
}

/// Generated Cap'n Proto bindings for `quic_metadata_protocol.capnp`.
pub mod quic_metadata_protocol_capnp {
    #![allow(clippy::all)]
    #![allow(unused_imports)]
    #![allow(missing_docs)]
    include!(concat!(env!("OUT_DIR"), "/quic_metadata_protocol_capnp.rs"));
}

pub use cloudflared::{
    CloudflaredHandler, RegisterUdpSessionResponse, UpdateConfigurationResponse, serve_cloudflared,
};
pub use error::RpcError;
pub use io::AsyncStream;
pub use quic::{
    ConnectRequest, ConnectResponse, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE,
    HTTP_HEADER_KEY, HTTP_HOST_KEY, HTTP_METHOD_KEY, HTTP_STATUS_KEY, PROTOCOL_V1,
    RPC_STREAM_PROTOCOL_SIGNATURE,
};
pub use rpc::{Incoming, RpcClient, read_incoming, send_exception};
pub use tunnel::{
    ClientInformation, ConnectionDetails, ConnectionError, ConnectionOptions, ConnectionResponse,
    RegistrationFailure, TunnelAuthentication, TunnelClient,
};
