# Changelog

## Unreleased

### Fixes

- WebSocket and TCP streams no longer hang when the origin stops reading until its own replies are read. Each direction of a stream used to wait while the other one was blocked on a write, so both sides could wait on each other forever.
- When one side of a WebSocket or TCP stream fails, for example because the client disconnected abruptly, the other side is closed too. It used to be left open, so an origin waiting for the client kept the stream and its task alive until the origin gave up on its own, which an idle WebSocket server may never do.

## 0.4.1

### Fixes

- HTTP/2 edge connections turn on TCP keep-alive (15 seconds idle, then a probe every 15 seconds), as cloudflared's do. An idle connection used to stay open forever after its network path died, so the tunnel never reconnected. `configure_socket` can change or turn off these settings.
- Reconnect delays stop growing at 32 times `backoff` (32 seconds by default), as cloudflared's do. They used to keep doubling up to 2^30 times `backoff`, so after a long network outage a tunnel could wait hours or days before trying again.

## 0.4.0

### Breaking changes

- `libcfd::Error` and `edge::Error` no longer implement `From` for `h2`, `quiche` or `boring` errors, so those crates can be upgraded without breaking yours.
- `libcfd::Error` no longer implements `From<String>`. Origin handlers report failures with their responder's `fail` method.
- The public error enums in both crates are `#[non_exhaustive]`, because their variants depend on enabled features. Add a wildcard arm to exhaustive matches.
- Renamed `RunOptions::ca_cert_pem` and `EdgeOptions::ca_cert_pem` to `ca_certificate_pem`.
- Renamed `QuickTunnel::secret` to `tunnel_secret`, matching `NamedTunnel`. The serialized field is still `secret`, so saved quick tunnels still load.
- `EdgeOptions`, `RunOptions` and `QuickTunnelOptions` have a new `configure_socket` field. Struct literals that list every field need `..Default::default()`.
- libcfd-rpc: renamed `ClientInformation::arch` to `architecture` and `TunnelAuth` to `TunnelAuthentication`. `quic::encode_connect_request` and `encode_connect_response` return bytes, and the unused `write_connect_request` and `read_connect_response` are gone.

### Added

- `configure_socket` adjusts each socket libcfd opens before it binds or connects, for example to bind it to a network interface. Host names are still resolved by the system resolver.

### Fixes

- `AxumOrigin` no longer drops bytes from request bodies that arrive in several chunks.
- Responses that carry cloudflared's tracing header no longer panic on HTTP/2.
- Responders work when no edge transport feature is enabled, so `axum-origin` builds on its own.
- HTTP/2 drains unread request bodies inside the stream's own task instead of a task detached from `Drop`.
- QUIC error responses finish the stream instead of resetting it, so the edge receives the error.
- SRV discovery works with IPv6 resolvers and validates the DNS question section.
- `unregisterUdpSession` calls reach the handler.
- quiche: stream resets reach the edge without waiting for the next timer, streams no longer hang when the socket fails, and system root certificates load the same way as with the rustls transports.
- Quick tunnel creation uses one timeout for the whole request, limits the response size, and handles chunked responses.
- Credentials files and connector tokens are validated the same way.
- Shutdown during registration closes the QUIC connection cleanly.
- `Transport::Auto` falls back to HTTP/2 after `maximum_quic_failures` failed QUIC connections. It used to count one failure per pass over every edge address, which delayed the fallback by many minutes on networks that drop UDP.

### Examples

The examples are now `quick_tunnel`, `named_tunnel`, `websocket_echo`, `tcp_forward` and `axum_router`. `h2_tunnel` became the `--http2` option of `named_tunnel`.
