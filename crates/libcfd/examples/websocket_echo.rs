//! Echoes WebSocket messages on a temporary `*.trycloudflare.com` URL.
//!
//! ```text
//! cargo run -p libcfd --example websocket_echo
//! ```
//!
//! Connect with any WebSocket client, for example
//! `websocat wss://<printed-host>/`. Serves until Ctrl-C.
//!
//! libcfd hands the origin raw bytes after the upgrade. This example gives
//! libcfd one end of an in-memory pipe and runs a WebSocket library on the
//! other end, which works the same way for any protocol library.

use futures_util::{SinkExt, StreamExt};
use libcfd::{
    Body, EdgeConnector, EdgeOptions, HttpOrigin, HttpResponder, Origin, QuickTunnelOptions,
    Request, Response, Stream, StreamOrigin, Tunnel, WebSocketConnection, WebSocketResponder,
    create_quick_tunnel, websocket_accept,
};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::compat::TokioAsyncReadCompatExt;

/// Plain HTTP requests get a hint instead of an error page.
struct UseWebSocket;

impl HttpOrigin for UseWebSocket {
    fn handle(&self, _request: Request, respond: HttpResponder) {
        respond.send(Response::new(
            http::StatusCode::UPGRADE_REQUIRED,
            http::HeaderMap::new(),
            Body::from_bytes(b"connect with a WebSocket client\n".to_vec()),
        ));
    }
}

struct Echo;

impl StreamOrigin<WebSocketResponder> for Echo {
    fn connect(&self, request: Request, respond: WebSocketResponder) {
        let Some(key) = request
            .headers
            .get(http::header::SEC_WEBSOCKET_KEY)
            .and_then(|key| key.to_str().ok())
        else {
            return respond.fail("missing Sec-WebSocket-Key");
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::SEC_WEBSOCKET_ACCEPT,
            websocket_accept(key)
                .parse()
                .expect("base64 is a valid header value"),
        );

        let (application_end, libcfd_end) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let mut websocket =
                WebSocketStream::from_raw_socket(application_end, Role::Server, None).await;
            // tungstenite answers pings and close frames itself.
            while let Some(Ok(message)) = websocket.next().await {
                if (message.is_text() || message.is_binary())
                    && websocket.send(message).await.is_err()
                {
                    break;
                }
            }
        });

        respond.upgrade(WebSocketConnection {
            response: Response::new(
                http::StatusCode::SWITCHING_PROTOCOLS,
                headers,
                Body::empty(),
            ),
            origin: Stream::from_io(libcfd_end.compat()),
        });
    }
}

#[tokio::main]
async fn main() -> Result<(), libcfd::Error> {
    tracing_subscriber::fmt::init();

    let tunnel = create_quick_tunnel(&QuickTunnelOptions::default()).await?;
    println!(
        "serving on {}",
        tunnel.url().replacen("https://", "wss://", 1)
    );

    let origin = Origin::http(UseWebSocket).with_websocket(Echo);
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    EdgeConnector::new(EdgeOptions::default())
        .run(Tunnel::quick(tunnel), origin, shutdown)
        .await
}
