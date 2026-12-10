//! Runs a named tunnel and prints the hostnames the edge routes to it.
//!
//! ```text
//! cargo run -p libcfd --example named_tunnel -- /path/to/credentials.json
//! cargo run -p libcfd --example named_tunnel -- <connector-token> --http2
//! ```
//!
//! The first argument is either the credentials file `cloudflared tunnel
//! create` writes, or the connector token the Zero Trust dashboard shows.
//! Prefer the file: a token on the command line ends up in shell history.
//! `--http2` uses the HTTP/2 transport instead of starting with QUIC.
//!
//! For a remotely managed tunnel the edge pushes the tunnel's configuration
//! after registering, which includes the public hostnames. Serves a "hello"
//! page on each of them until Ctrl-C.

use std::sync::Arc;

use libcfd::{
    Body, EdgeConnector, EdgeOptions, HttpOrigin, HttpResponder, NamedTunnel, Origin,
    RemoteConfiguration, Request, Response, Transport, Tunnel,
};

struct Hello;

impl HttpOrigin for Hello {
    fn handle(&self, request: Request, respond: HttpResponder) {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        let text = format!(
            "hello from a named tunnel\n{} {}\n",
            request.method, request.uri
        );
        respond.send(Response::new(
            http::StatusCode::OK,
            headers,
            Body::from_bytes(text.into_bytes()),
        ));
    }
}

fn print_hostnames(configuration: RemoteConfiguration) {
    for hostname in &configuration.hostnames {
        println!("routed: https://{hostname}/");
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let mut arguments = std::env::args().skip(1);
    let credentials = arguments
        .next()
        .ok_or("usage: named_tunnel <credentials.json | connector-token> [--http2]")?;
    let transport = match arguments.next().as_deref() {
        Some("--http2") => Transport::H2,
        Some(other) => return Err(format!("unknown option {other}").into()),
        None => Transport::Auto,
    };

    let tunnel = if std::path::Path::new(&credentials).is_file() {
        NamedTunnel::from_credentials_file(&credentials)?
    } else {
        NamedTunnel::from_token(&credentials)?
    };
    println!("running tunnel {}", tunnel.tunnel_identifier);

    let connector = EdgeConnector::new(EdgeOptions {
        transport,
        on_remote_configuration: Some(Arc::new(print_hostnames)),
        ..EdgeOptions::default()
    });
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    connector
        .run(Tunnel::named(tunnel), Origin::http(Hello), shutdown)
        .await?;
    Ok(())
}
