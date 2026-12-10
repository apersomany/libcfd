//! Serves a "hello" page on a temporary `*.trycloudflare.com` URL.
//!
//! ```text
//! cargo run -p libcfd --example quick_tunnel
//! ```
//!
//! Prints the public URL, then serves until Ctrl-C.

use libcfd::{
    Body, HttpOrigin, HttpResponder, QuickTunnelOptions, Request, Response, RunOptions,
    create_quick_tunnel, run_quick_tunnel,
};

struct Hello;

impl HttpOrigin for Hello {
    fn handle(&self, request: Request, respond: HttpResponder) {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let text = format!("hello from libcfd\n{} {}\n", request.method, request.uri);
        respond.send(Response::new(
            http::StatusCode::OK,
            headers,
            Body::from_bytes(text.into_bytes()),
        ));
    }
}

#[tokio::main]
async fn main() -> Result<(), libcfd::Error> {
    tracing_subscriber::fmt::init();

    let tunnel = create_quick_tunnel(&QuickTunnelOptions::default()).await?;
    println!("serving on {}", tunnel.url());

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    run_quick_tunnel(tunnel, Hello, shutdown, &RunOptions::default()).await
}
