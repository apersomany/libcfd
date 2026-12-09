//! Live-edge quick tunnel tests.
//!
//! These talk to the real Cloudflare edge and the trycloudflare.com API, so
//! they are ignored by default and only run on demand. See `CONTRIBUTING.md`
//! for opt-in live-test instructions, filters, feature selection, and
//! prerequisites.
//!
//! Credentials are cached in `tests/state/quick_tunnel.json` (gitignored)
//! and reused across runs; a cached tunnel that fails to serve is replaced
//! once. The secret is never printed or logged. Live tests must run with a
//! single test thread (`--test-threads=1`) because they reuse one tunnel
//! identity.

#![cfg(feature = "quick-tunnel")]

use super::support::{initialize_logging, run};
use libcfd::Transport;

#[cfg(quic_quinn)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_quick_quic_quinn_serves_http() {
    initialize_logging();
    run::quick_http_live_test(Transport::Quic, "quick-quinn", "/hello")
        .await
        .expect("quick tunnel over quinn should serve http");
}

#[cfg(feature = "h2-edge")]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_quick_h2_serves_http() {
    initialize_logging();
    run::quick_http_live_test(Transport::H2, "quick-h2", "/hello")
        .await
        .expect("quick tunnel over http/2 should serve http");
}

#[cfg(quic_quiche)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_quick_quic_quiche_serves_http() {
    initialize_logging();
    run::quick_http_live_test(Transport::Quic, "quick-quiche", "/hello")
        .await
        .expect("quick tunnel over quiche should serve http");
}

#[cfg(quic_quinn)]
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_quick_quic_quinn_serves_websocket() {
    initialize_logging();
    run::quick_websocket_live_test(Transport::Quic, "quick-quinn")
        .await
        .expect("quick tunnel should serve a websocket echo");
}
