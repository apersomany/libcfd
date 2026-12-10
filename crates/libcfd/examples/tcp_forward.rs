//! Forwards TCP connections from a named tunnel to a local service.
//!
//! ```text
//! cargo run -p libcfd --example tcp_forward -- /path/to/credentials.json 127.0.0.1:22
//! ```
//!
//! Needs a named tunnel with a `tcp://` ingress rule; quick tunnels carry
//! only HTTP and WebSocket traffic. Clients reach the service through
//! `cloudflared access tcp --hostname <hostname>`. Each TCP stream the edge
//! opens is connected to the address given as the second argument. Serves
//! until Ctrl-C.

use std::net::SocketAddr;

use libcfd::{
    Body, EdgeConnector, EdgeOptions, HttpOrigin, HttpResponder, NamedTunnel, Origin, Request,
    Response, Stream, StreamOrigin, TcpResponder, Tunnel,
};
use tokio_util::compat::TokioAsyncReadCompatExt;

/// Rejects HTTP requests; this tunnel only forwards TCP.
struct NotFound;

impl HttpOrigin for NotFound {
    fn handle(&self, _request: Request, respond: HttpResponder) {
        respond.send(Response::new(
            http::StatusCode::NOT_FOUND,
            http::HeaderMap::new(),
            Body::empty(),
        ));
    }
}

struct Forward {
    target: SocketAddr,
}

impl StreamOrigin<TcpResponder> for Forward {
    fn connect(&self, _request: Request, respond: TcpResponder) {
        let target = self.target;
        tokio::spawn(async move {
            match tokio::net::TcpStream::connect(target).await {
                Ok(socket) => respond.stream(Stream::from_io(socket.compat())),
                Err(error) => respond.fail(format!("connecting to {target}: {error}")),
            }
        });
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let mut arguments = std::env::args().skip(1);
    let (Some(credentials), Some(target)) = (arguments.next(), arguments.next()) else {
        return Err("usage: tcp_forward <credentials.json> <host:port>".into());
    };
    let target: SocketAddr = target.parse()?;
    let tunnel = NamedTunnel::from_credentials_file(&credentials)?;
    println!("forwarding tunnel {} to {target}", tunnel.tunnel_identifier);

    let origin = Origin::http(NotFound).with_tcp(Forward { target });
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    EdgeConnector::new(EdgeOptions::default())
        .run(Tunnel::named(tunnel), origin, shutdown)
        .await?;
    Ok(())
}
