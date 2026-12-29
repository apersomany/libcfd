# libcfd

[![crates.io](https://img.shields.io/crates/v/libcfd.svg)](https://crates.io/crates/libcfd)
[![docs.rs](https://img.shields.io/docsrs/libcfd)](https://docs.rs/libcfd)
[![license](https://img.shields.io/crates/l/libcfd.svg)](LICENSE)

A Cloudflare Tunnel client as a Rust library.

libcfd connects to the Cloudflare edge and serves tunnel traffic through handlers in your own process, so you don't need to run `cloudflared` alongside your application.

- Quick tunnels (`*.trycloudflare.com`) and named tunnels (credentials file or connector token)
- QUIC and HTTP/2 edge transports, with automatic fallback
- HTTP, WebSocket and TCP origins
- Reconnection with exponential backoff and graceful shutdown
- Optional [axum](https://crates.io/crates/axum) integration

## Installation

```toml
[dependencies]
libcfd = "0.4"
http = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal"] }
```

libcfd's API exposes no runtime types, but its networking runs on [Tokio](https://tokio.rs): call it from inside a Tokio runtime with I/O and time enabled. Request and response types come from the [`http`](https://crates.io/crates/http) crate.

## Quick start

Expose an HTTP handler on a temporary public URL:

```rust,no_run
use libcfd::{
    Body, HttpOrigin, HttpResponder, QuickTunnelOptions, Request, Response, RunOptions,
    create_quick_tunnel, run_quick_tunnel,
};

struct Hello;

impl HttpOrigin for Hello {
    fn handle(&self, _request: Request, respond: HttpResponder) {
        respond.send(Response::new(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            Body::from_bytes(b"hello from libcfd".to_vec()),
        ));
    }
}

#[tokio::main]
async fn main() -> Result<(), libcfd::Error> {
    let tunnel = create_quick_tunnel(&QuickTunnelOptions::default()).await?;
    println!("listening on {}", tunnel.url());

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    run_quick_tunnel(tunnel, Hello, shutdown, &RunOptions::default()).await
}
```

For named tunnels, WebSocket/TCP origins or transport selection, use `EdgeConnector`:

```rust,ignore
use libcfd::{EdgeConnector, EdgeOptions, NamedTunnel, Origin, Tunnel};

let tunnel = NamedTunnel::from_credentials_file("credentials.json")?;
let origin = Origin::http(MyHttp).with_websocket(MyWebSocket).with_tcp(MyTcp);

EdgeConnector::new(EdgeOptions::default())
    .run(Tunnel::named(tunnel), origin, shutdown)
    .await?;
```

More complete programs are in [`crates/libcfd/examples`](crates/libcfd/examples):

| Example | What it shows |
|---|---|
| `quick_tunnel` | The smallest program: an HTTP handler on a temporary URL |
| `named_tunnel` | A named tunnel from a credentials file or connector token, with transport choice |
| `websocket_echo` | A WebSocket origin backed by a WebSocket library |
| `tcp_forward` | Forwarding a named tunnel's TCP traffic to a local service |
| `axum_router` | Serving an axum `Router` (needs the `axum-origin` feature) |

```sh
cargo run -p libcfd --example quick_tunnel
```

## Writing origins

Origin handlers are synchronous and must not block. Each request comes with a single-use responder. Either respond right away, or move the responder into a task you spawn and respond from there:

```rust,ignore
impl HttpOrigin for MyOrigin {
    fn handle(&self, request: Request, respond: HttpResponder) {
        tokio::spawn(async move {
            let response = build_response(request).await;
            respond.send(response);
        });
    }
}
```

If a responder is dropped without sending anything, the request fails with an error. `AxumOrigin` does the spawning for you, for HTTP only. Tasks it or you spawn belong to your application, so stopping the tunnel does not cancel them.

## Feature flags

| Feature | Default | Description |
|---|:---:|---|
| `quick-tunnel` | ✓ | Quick tunnels via trycloudflare.com |
| `named-tunnel` | ✓ | Named tunnels from credentials files or connector tokens |
| `quic-edge` | ✓ | QUIC transport; enables `quic-edge-quinn` |
| `quic-edge-quinn` | ✓ | QUIC using quinn and rustls (pure Rust) |
| `h2-edge` | ✓ | HTTP/2 transport |
| `quic-edge-quiche` | | QUIC transport using quiche (BoringSSL); replaces quinn when enabled |
| `axum-origin` | | `AxumOrigin` adapter for axum routers (HTTP only) |

Automatic QUIC-to-HTTP/2 fallback (`Transport::Auto`) requires both transports. The quiche backend needs cmake and libclang to build BoringSSL.

## Shutdown

Each run function takes a shutdown future. When it resolves, libcfd asks the edge to unregister the connection and keeps serving until the edge confirms, because the edge routes requests to the connection until then. It then waits for in-flight requests to finish and closes the connection. `grace_period` limits each of these steps, not the shutdown as a whole.

Dropping the run future instead closes the connection and stops libcfd's own tasks at once, without unregistering or waiting for requests. Tasks you spawned for origin work keep running either way.

## Security

Tunnel credentials redact their secrets in `Debug` output. Serialized credentials and the raw fields still contain them, so keep those out of logs. libcfd logs through [`tracing`](https://crates.io/crates/tracing) and never installs a global subscriber.

Edge connections trust:

- the system CA bundle on Unix-like systems, unless you set `EdgeOptions::load_system_roots` to `false` to skip reading CA files
- the Cloudflare origin root certificates bundled with libcfd
- the Mozilla roots from `webpki-roots`, except with the quiche backend
- any extra CA you pass in `EdgeOptions::ca_certificate_pem`

Creating a quick tunnel trusts only the `webpki-roots` certificates.

## Crates

| Crate | Description |
|---|---|
| [`libcfd`](https://crates.io/crates/libcfd) | Tunnel, edge and origin APIs |
| [`libcfd-rpc`](https://crates.io/crates/libcfd-rpc) | Cap'n Proto RPC used for tunnel registration. Most users don't need to depend on it directly. |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build, test and live-test instructions.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). libcfd is an independent implementation and is not affiliated with Cloudflare.

## Star History

<a href="https://www.star-history.com/#apersomany/libcfd&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=apersomany/libcfd&type=Date&theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=apersomany/libcfd&type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=apersomany/libcfd&type=Date">
  </picture>
</a>
