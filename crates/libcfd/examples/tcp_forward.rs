//! Forwards TCP connections from a named tunnel to a local service.
//!
//! ```text
//! cargo run -p libcfd --example tcp_forward -- /path/to/credentials.json 127.0.0.1:22
//! ```
//!
//! Needs a named tunnel with a `tcp://` ingress rule; clients reach the
//! service through `cloudflared access tcp --hostname <hostname>`. The edge
//! carries such a connection as a WebSocket whose binary messages hold the
//! TCP bytes, so this example unwraps them and forwards the bytes to the
//! address given as the second argument. (`Origin::with_tcp` handles raw TCP
//! streams, which the edge opens only for private network routes.) Serves
//! until Ctrl-C.

use std::net::SocketAddr;

use futures_util::{SinkExt, StreamExt};
use libcfd::{
    Body, EdgeConnector, EdgeOptions, HttpOrigin, HttpResponder, NamedTunnel, Origin, Request,
    Response, Stream, StreamOrigin, Tunnel, WebSocketConnection, WebSocketResponder,
    websocket_accept,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::Role};
use tokio_util::compat::TokioAsyncReadCompatExt;

/// Rejects plain HTTP requests; this tunnel only forwards TCP.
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

impl StreamOrigin<WebSocketResponder> for Forward {
    fn connect(&self, request: Request, respond: WebSocketResponder) {
        let Some(accept) = request
            .headers
            .get(http::header::SEC_WEBSOCKET_KEY)
            .and_then(|key| key.to_str().ok())
            .map(websocket_accept)
        else {
            return respond.fail("missing Sec-WebSocket-Key");
        };
        let target = self.target;
        tokio::spawn(async move {
            let socket = match TcpStream::connect(target).await {
                Ok(socket) => socket,
                Err(error) => return respond.fail(format!("connecting to {target}: {error}")),
            };
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::SEC_WEBSOCKET_ACCEPT,
                accept.parse().expect("base64 is a valid header value"),
            );
            let (application_end, libcfd_end) = tokio::io::duplex(64 * 1024);
            respond.upgrade(WebSocketConnection {
                response: Response::new(
                    http::StatusCode::SWITCHING_PROTOCOLS,
                    headers,
                    Body::empty(),
                ),
                origin: Stream::from_io(libcfd_end.compat()),
            });
            forward(application_end, socket).await;
        });
    }
}

/// Copies the TCP bytes inside WebSocket messages to `socket`, and what
/// `socket` sends back into binary messages, until both sides end.
async fn forward(client: DuplexStream, mut socket: TcpStream) {
    let websocket = WebSocketStream::from_raw_socket(client, Role::Server, None).await;
    let (mut to_client, mut from_client) = websocket.split();
    let (mut from_service, mut to_service) = socket.split();
    let upstream = async {
        while let Some(Ok(message)) = from_client.next().await {
            if (message.is_binary() || message.is_text())
                && to_service.write_all(&message.into_data()).await.is_err()
            {
                break;
            }
        }
        let _ = to_service.shutdown().await;
    };
    let downstream = async {
        let mut buffer = vec![0u8; 16 * 1024];
        while let Ok(length @ 1..) = from_service.read(&mut buffer).await {
            let message = Message::binary(buffer[..length].to_vec());
            if to_client.send(message).await.is_err() {
                break;
            }
        }
        let _ = to_client.close().await;
    };
    tokio::join!(upstream, downstream);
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

    let origin = Origin::http(NotFound).with_websocket(Forward { target });
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    EdgeConnector::new(EdgeOptions::default())
        .run(Tunnel::named(tunnel), origin, shutdown)
        .await?;
    Ok(())
}
