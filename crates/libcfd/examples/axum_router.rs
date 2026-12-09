//! Serves an axum `Router` on a temporary `*.trycloudflare.com` URL.
//!
//! ```text
//! cargo run -p libcfd --example axum_router --features axum-origin
//! ```
//!
//! Try `curl <printed-url>/` and `curl -d hi <printed-url>/echo`. Serves
//! until Ctrl-C.
//!
//! `AxumOrigin` handles HTTP only. axum's WebSocket support takes over the
//! upgraded connection itself and never exposes the raw stream libcfd needs,
//! so serve WebSockets with a `StreamOrigin` instead (see `websocket_echo`).

use axum::Router;
use axum::routing::{get, post};
use libcfd::{AxumOrigin, QuickTunnelOptions, RunOptions, create_quick_tunnel, run_quick_tunnel};

#[tokio::main]
async fn main() -> Result<(), libcfd::Error> {
    tracing_subscriber::fmt::init();

    let router = Router::new()
        .route("/", get(|| async { "hello from axum\n" }))
        .route("/echo", post(|body: String| async move { body }));

    let tunnel = create_quick_tunnel(&QuickTunnelOptions::default()).await?;
    println!("serving on {}", tunnel.url());

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    run_quick_tunnel(
        tunnel,
        AxumOrigin::new(router),
        shutdown,
        &RunOptions::default(),
    )
    .await
}
