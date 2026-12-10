//! Live-edge named tunnel tests.
//!
//! These are ignored by default and run only on demand with
//! `NAMED_TUNNEL_TOKEN` set in the environment; no token file is read.
//! See `CONTRIBUTING.md` for opt-in live-test instructions, filters, feature
//! selection, and prerequisites. The token is written as a
//! credentials file in the live-test state directory, loaded back through
//! the credentials-file path,
//! and the edge's remotely managed configuration supplies the routed hostname
//! used for the public request. The raw token is never stored in generated
//! state.
//!
//! The WebSocket and TCP tests are independent of the HTTP tests so an
//! unavailable route produces a clear prerequisite failure instead of a
//! confusing assertion. Live tests must run with `--test-threads=1`.

#![cfg(feature = "named-tunnel")]

use super::support::{initialize_logging, run};
use libcfd::Transport;

#[cfg(quic_quinn)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_named_quic_quinn_remote_configuration_serves_http() {
    initialize_logging();
    run::named_http_live_test(Transport::Quic, "named-quinn")
        .await
        .expect("named tunnel over quinn should serve http");
}

#[cfg(feature = "h2-edge")]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_named_h2_remote_configuration_serves_http() {
    initialize_logging();
    run::named_http_live_test(Transport::H2, "named-h2")
        .await
        .expect("named tunnel over http/2 should serve http");
}

#[cfg(quic_quiche)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_named_quic_quiche_remote_configuration_serves_http() {
    initialize_logging();
    run::named_http_live_test(Transport::Quic, "named-quiche")
        .await
        .expect("named tunnel over quiche should serve http");
}

#[cfg(quic_quinn)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_named_quic_quinn_serves_websocket() {
    initialize_logging();
    run::named_websocket_live_test(Transport::Quic, "named-quinn")
        .await
        .expect("named tunnel should serve a websocket echo");
}

#[cfg(quic_quinn)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_named_quic_quinn_serves_tcp() {
    initialize_logging();
    run::named_tcp_live_test(Transport::Quic, "named-quinn")
        .await
        .expect("named tunnel should serve bytes through its tcp route");
}
