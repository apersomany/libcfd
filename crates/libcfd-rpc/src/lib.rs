#![warn(missing_docs)]

//! Cloudflare Tunnel RPC for [`libcfd`](https://docs.rs/libcfd).
//!
//! This crate implements the Cap'n Proto messages and the minimal RPC client
//! that `libcfd` uses to register tunnel connections with the edge. Most
//! applications should depend on `libcfd` and not use this crate directly.
//!
//! [`tunnel::TunnelClient`] is the typed registration API.
//! [`RpcClient::call`] is the lower-level call boundary. Both run over any
//! [`AsyncStream`] (`futures_io` traits) and return `Send` futures.

/// Server side of the edge's `CloudflaredServer` calls.
pub mod cloudflared;
/// RPC errors.
pub mod error;
/// Stream framing and message I/O.
pub mod io;
/// Plain-Rust types for the QUIC per-stream metadata protocol.
pub mod quic;
/// The minimal Cap'n Proto RPC client.
pub mod rpc;
/// The typed tunnel registration facade.
pub mod tunnel;

pub mod rpc_capnp {
    #![allow(clippy::all)]
    #![allow(unused_imports)]
    #![allow(missing_docs)]
    include!(concat!(env!("OUT_DIR"), "/rpc_capnp.rs"));
}

pub mod tunnelrpc_capnp {
    #![allow(clippy::all)]
    #![allow(unused_imports)]
    #![allow(missing_docs)]
    include!(concat!(env!("OUT_DIR"), "/tunnelrpc_capnp.rs"));
}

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
