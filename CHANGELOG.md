# Changelog

## Unreleased

### Fixes

- WebSocket and TCP streams no longer hang when the origin stops reading until its own replies are read. Each direction of a stream used to wait while the other one was blocked on a write, so both sides could wait on each other forever.
- Edge discovery keeps waiting when a DNS reply for another query arrives first, as standard resolvers do. It used to give up on that reply, so the tunnel fell back to the default edge hostnames and lost the configured region.
- HTTP/2 answers the edge's configuration pushes with cloudflared's reply, `{"lastAppliedVersion":N,"err":null}`. It used to send `latestAppliedVersion` and an empty-string `err`, so the edge could not read which configuration version the connection applied.
- HTTP/2 stops streaming a response when the edge resets its stream, for example because the visitor closed the page. A response whose body was waiting for data, such as an idle event stream, used to keep its task and the origin body alive until the origin sent more data, possibly forever, and held up shutdown for the whole grace period.
- Responses that finish while an HTTP/2 connection shuts down reach the edge. libcfd used to drop the connection as soon as the last request finished, before its final frames were sent, so those responses were often cut off.
- HTTP/2 passes response header values that are not valid UTF-8 (for example Latin-1 file names) to the edge unchanged. Each invalid byte used to be replaced with `U+FFFD`, so visitors received different bytes than the origin sent.
- TCP streams over HTTP/2 keep the destination port. The request handed to the TCP handler used to carry only the host (`http://db.internal/` instead of `http://db.internal:5432/`), so handlers could not tell which port to connect to; QUIC already kept it.
- Remote configuration pushes with a version no newer than the one already applied are ignored, as in cloudflared. Each push is handled in its own stream task, so two quick pushes could be applied out of order, leaving the older configuration in place and calling `on_remote_configuration` with it last.
- HTTP and WebSocket requests over HTTP/2 carry a `Host` header, as they do over QUIC. The edge sends the host only as the HTTP/2 `:authority`, so handlers that route by `Host` found none after a fallback to HTTP/2.
- quiche: a request stream that libcfd gives up on (a malformed request, an origin error, an RPC stream that ends) now ends and stops receiving, as with quinn. The edge used to wait on it until its own timeout, and leftover request bytes could make the same stream be served again as a new, garbled request.
- quiche: dropping a connection (a failed or timed-out registration, or a cancelled run) sends the edge a CONNECTION_CLOSE, as quinn does. The edge used to keep routing requests to the dead connection until its idle timeout.
- QUIC: an RPC stream the edge opens (to push configuration or ask about UDP sessions) is closed after 5 seconds, as cloudflared does. A stream the edge left open used to hold a task and one of the connection's incoming-stream slots until the connection ended.
- QUIC: a response that is cut short (its task aborted when the shutdown grace period runs out, or a panic in the origin's body) now resets the stream. It used to end with a normal FIN, so the edge could pass a truncated response to the client as complete. Request streams libcfd rejects before answering are reset too, as cloudflared does.
- `create_quick_tunnel` tries every address the API host resolves to, in order, until one accepts. It used to try only the first, so on a machine with an IPv6 address but no working IPv6 route the request failed even though IPv4 worked.
- `create_quick_tunnel` accepts a complete response from a server that closes the connection without a TLS `close_notify`. It used to throw the response away and fail with an unexpected-EOF error. A body shorter than its `Content-Length` or chunked framing is still rejected.
- A `create_quick_tunnel` request that runs past `http_timeout` fails with `QuickTunnelRequest` carrying an `io::ErrorKind::TimedOut` error, like other failed requests. It used to be reported as `QuickTunnelApi`, the error for a service that rejected the request.
- An HTTP error status from the quick tunnel API is returned as the new `tunnel::Error::QuickTunnelStatus`, which carries the status code, so callers can tell a 429 rate limit from other failures without matching on the message. It used to be folded into the `QuickTunnelApi` message.
- When one side of a WebSocket or TCP stream fails, for example because the client disconnected abruptly, the other side is closed too. It used to be left open, so an origin waiting for the client kept the stream and its task alive until the origin gave up on its own, which an idle WebSocket server may never do.
- TCP connections, including HTTP/2 edge connections, turn off Nagle's algorithm (`TCP_NODELAY`), as cloudflared's do. Small HTTP/2 frames such as response headers used to wait for the edge to acknowledge earlier data, which could add tens to hundreds of milliseconds to responses. `configure_socket` can turn it back on.
- On Windows, edge discovery runs `netsh` without opening a console window. A GUI application without a console used to flash two console windows each time the tunnel looked up edge addresses, which it does when it starts and again while it reconnects.
- Edge discovery reads `nameserver` lines in `/etc/resolv.conf` that have a comment or other text after the address, as the C library does. It used to skip them, so SRV discovery fell back to 1.1.1.1 and, where that was blocked, to the default edge hostnames, dropping the configured region.
- QUIC (quinn): the lock file moves quinn-proto to 0.11.19 and quinn-udp to 0.5.16, which fix published advisories. With the old versions a forged Retry packet answering the first handshake packet could make the client abort while allocating memory (RUSTSEC-2026-0524), an oversized UDP datagram could keep the receive task spinning on macOS (RUSTSEC-2026-0538), and a peer could open more streams or queue more frames than its limits allow (RUSTSEC-2026-0523, -0339, -0341, -0342). Applications have their own lock files and need `cargo update -p quinn-proto -p quinn-udp` too.
- TLS: libcfd now requires webpki-roots 1.0.10 or newer, and the lock file moves to webpki-roots 1.0.12, rustls 0.23.48 and rustls-webpki 0.103.17. Older webpki-roots bundled the emSign ECC Root CA - G3, and older rustls-webpki accepted certificate chains through distrusted emSign intermediates whose private keys are public (RUSTSEC-2026-0381, RUSTSEC-2026-0382), so those chains could pass verification for the edge and the quick tunnel API. rustls 0.23.48 also rejects TLS 1.3 handshake messages sent at the wrong encryption level (RUSTSEC-2026-0285). Applications should run `cargo update -p rustls-webpki` as well, since rustls does not require the fixed version.
- HTTP/2: the lock file moves h2 to 0.4.21. Versions before 0.4.16 queued empty DATA frames from the peer without limit (RUSTSEC-2026-0258), so an edge connection could grow memory on a stream libcfd was not reading.
- The lock file moves serde_json to 1.0.157, tokio to 1.54.2, and serde and pin-project-lite off yanked releases, so `cargo audit` reports nothing. The serde_json advisories (RUSTSEC-2026-0649, -0650, -0659) and the tokio one (RUSTSEC-2026-0386) do not affect libcfd itself: it does not enable `raw_value`, deserialize maps with `bool` keys, or use `AsyncFd`.
- HTTP/2: when an origin handler fails, or no handler exists for a WebSocket or TCP request, libcfd answers with a bodyless 502 marked as coming from cloudflared, as cloudflared does, so the edge shows its own error page. It used to send the failure message as the body of a response marked as coming from the origin, so visitors could read internal details such as upstream addresses or error text; over QUIC the message already travelled in the protocol's error field, not as a body. The message is now logged at debug level.
- Error messages built from a quick tunnel API response (the body of an HTTP error status, or the service's own error message) keep at most 512 characters and escape control characters. They used to carry the whole body, up to 1 MiB, with raw line breaks and terminal escape sequences, so a hostile or misconfigured service could flood logs or forge log lines through them.
- `create_quick_tunnel` rejects a response whose `hostname` is not a DNS name (with or without a leading `https://`). It used to accept any text, including line breaks, slashes or an `@`, and `QuickTunnel::url` passed it on as the tunnel's public URL.
- Draining the unread part of a request body after the response now stops after 5 seconds in total, over both QUIC and HTTP/2. The time limit used to apply to each read, so a body that kept arriving a byte at a time held the request's task and stream for hours.
- QUIC requests whose method is not a valid HTTP method are rejected, as cloudflared rejects them. They used to be handed to the HTTP handler as `GET` requests.
- An HTTP/2 request whose `Cf-Cloudflared-Proxy-Src` header is empty is handled as an HTTP request, as in cloudflared. It used to be handed to the TCP handler.
- Require quiche 0.30.2 to prevent a response's FIN from being dropped when the edge acknowledges the final data before libcfd finishes the stream ([cloudflare/quiche#2525](https://github.com/cloudflare/quiche/issues/2525), [cloudflare/quiche#2804](https://github.com/cloudflare/quiche/pull/2804)).
- quiche: the connection driver no longer misses wake-ups. A stream read, write or finish that happened while the driver was busy used to wait for the driver's next 50 ms poll before its packets left, adding up to 50 ms to responses and slowing transfers.
- quiche: tunnels work on network paths that only carry smaller packets, such as many VPNs with a 1280-byte MTU. libcfd used to send 1350-byte packets from the start and quiche never goes back to smaller ones, so on a path that silently drops them small requests worked but any larger response hung. It now starts at 1200 bytes and probes for the largest size that fits; quinn already recovered by itself.
- quiche: reading a request body again after the edge reset it, or after libcfd stopped it, fails at once. quiche reports a reset only once, so the next read used to wait until the connection ended: a handler that read again hung, and libcfd kept each request whose upload was aborted for another 5 seconds after answering it.
- quiche: when the edge closes a connection, libcfd ends its requests and reconnects at once, as with quinn and cloudflared. It used to wait until quiche had finished draining, three probe timeouts later: about half a second at a 100 ms round trip, during which the tunnel had one connection fewer.
- quiche: the reason a connection closed is readable. The edge's own reason used to be printed as a list of byte values, and a connection libcfd gave up on itself, for example because the edge's certificate was not trusted, only said "connection closed"; it now names the TLS alert.
- Edge discovery asks for the SRV record cloudflared uses, `_v2-origintunneld._tcp.argotunnel.com`. It used to leave out the underscores and ask for a name that does not exist, so every lookup fell back to the default edge hostnames, and `region` and the `Endpoint` of named tunnel credentials never had any effect.
- A tunnel whose id is not a UUID fails at once with `InvalidTunnelIdentifier`: `EdgeConnector::run` checks it before connecting, and `create_quick_tunnel` rejects a response that carries one, as cloudflared does. The run used to connect to the edge, fail and reconnect forever without returning the error.
- WebSocket and TCP streams flush what they write to the origin. An origin stream that buffers, such as a TLS connection whose socket is full or a `BufWriter`, could keep the last part of what the client sent until the client sent more, so both sides waited on each other.
- `NamedTunnel::from_token` accepts a token with line breaks in it, such as the one at the end of a token file, as cloudflared does. It used to fail with "token is not valid base64". Base64 secrets in credentials files get the same treatment.
- A remote configuration with `"ingress":null` or a null rule field, and a quick tunnel API response with `"errors":null`, are accepted. That is how Go services write an empty list, and cloudflared reads it as one; libcfd used to reject the whole configuration or the created tunnel.
- An empty `EdgeOptions::region` counts as unset, as in cloudflared, so the `Endpoint` in named tunnel credentials still picks the edge region. The empty string used to replace it, and the tunnel connected to the global edge.
- `create_quick_tunnel` works with a `service_url` that has a port or an IPv6 address: the `Host` header now includes the port, which servers that route by host need, and an address such as `https://[::1]:8443` no longer fails with "invalid dns name".
- libcfd-rpc flushes the stream after each message, so `RpcClient` and `serve_cloudflared` also work over streams that buffer writes. They used to wait forever for the answer to a message that was still in the buffer. libcfd's own transports do not buffer and were not affected.
- libcfd-rpc: `LIBCFD_UPDATE_PREGENERATED=1 cargo build -p libcfd-rpc` refreshes the committed bindings after an ordinary build too. Cargo used to consider the build fresh and skip the script, so the command did nothing.
- libcfd-rpc: `decode_connect_request_bytes` and `decode_connect_response_bytes` accept a slice that starts at any address. A message that was not 8-byte aligned, such as part of a larger buffer, used to fail with "Detected unaligned segment".
- The `tcp_forward` example works for the `tcp://` routes it describes. The edge carries `cloudflared access tcp` connections as WebSockets, but the example only set a raw TCP handler, so every connection was refused with a 502. `Origin::with_tcp` now documents that raw TCP streams come from private network routes.
- HTTP/2: shutting down before the edge has answered the registration ends at once, as over QUIC. It used to wait for the 5-second registration timeout and then for the whole `grace_period` (35 seconds by default) when the edge stayed silent.
- HTTP/2: requests the edge sends in the moment between unregistering and reading the connection's GOAWAY are served. They used to be left unanswered until the connection closed, and each one held up shutdown for the whole `grace_period`.
- HTTP/2: a streamed response, WebSocket or TCP stream is no longer cut off when the edge lowers its flow-control window while libcfd is writing. The write could then report zero bytes written, which ended the stream with an error.
- A handler's body for a `HEAD` request, or for a 204 or 304 response, is no longer sent to the edge, as in cloudflared, whose HTTP server drops it. HTTP allows no body there, so an HTTP/2 client resets such a response as a protocol error, and a `HEAD` answered with an endless body (an event stream) never finished.
- Reconnecting waits the `backoff` delay between attempts on different edge addresses when the edge answers and then ends the connection or rejects the registration, as in cloudflared. libcfd used to try every resolved address one right after the other and only then wait, so a tunnel the edge was turning away sent a burst of registrations each time. Addresses that cannot be reached are still skipped at once.
- A registration the edge rejects as `Unauthorized` is tried again, up to five times with the usual reconnect delay, before the run ends with the error. The credentials of a tunnel created moments ago may not have reached the edge yet, and libcfd used to give up at once; cloudflared retries these rejections for the same reason.
- QUIC: an HTTP handler that answers before it has read the whole request body can read the rest. libcfd used to start discarding the body as soon as the response was sent, so the handler lost parts of it and still saw a normal end: a 1 MB upload saved in the background came out between 10 KB and 200 KB short, with no error. As over HTTP/2, libcfd now discards only a body the handler has dropped.
- QUIC: shutting a connection down waits until the edge has received the responses that just ended. libcfd used to close the connection as soon as the last request's task was done, which discards everything still being sent, so with quinn up to several megabytes at the end of a response were lost and visitors saw a broken download.
- `Transport::Auto` goes back to QUIC after a network outage. A few seconds without a network used up the allowed QUIC failures, and libcfd then stayed on HTTP/2 for as long as it ran, although QUIC had worked before. Once QUIC has worked, it now starts over with QUIC if HTTP/2 cannot connect either, and gives QUIC one try each time an HTTP/2 connection ends.
- The fallback edge hostnames follow the region. When the SRV lookup failed, a tunnel set to a region such as `us` or `fed` connected to the global `region1.v2.argotunnel.com` instead of `us-region1.v2.argotunnel.com`, so its traffic could leave the region without a word.
- A remote configuration that is already applied is not applied again after a reconnect, as in cloudflared. The edge pushes the configuration on every new connection, so `on_remote_configuration` used to run again after each reconnect, and an edge server that lagged behind could put an older configuration back.
- `create_quick_tunnel` moves on from an address that never answers. Such an address, for example over an IPv6 route that silently drops packets, used to take up the whole `http_timeout`, so the request failed although the next address worked. Each address now gets an even share of the time, as in Go.

### Security

Each of these let a visitor of a tunnel hold up or end its connections (denial of service). None exposed or changed data.

- QUIC: each connection accepts up to 16,384 concurrent request streams from the edge, up from 256 (cloudflared allows far more). WebSocket, TCP and other long-lived requests each hold a stream while they stay open, and once the limit was reached the connection took no new requests.
- QUIC stops streaming a response when the edge stops its stream, for example because the visitor closed the page, as cloudflared does. A response whose body was waiting for data, such as an idle event stream or a long poll, used to keep its task, the origin body and one of the connection's incoming-stream slots until the origin sent more data, possibly forever.
- quiche: a stream the edge stops after libcfd has queued the end of its response, for example because the visitor closed the page during a download, is released. quiche keeps a stopped stream until the stop is reported, and nothing asked for it once the response was finished, so each one held one of the connection's 256 incoming-stream slots until the connection ended.
- QUIC: a request the edge stops before the origin handler has answered, for example because the visitor gave up on a long poll or a slow page, is dropped at once, as is a WebSocket or TCP stream the edge resets or stops while the origin is idle. Both used to keep a task and one of the connection's incoming-stream slots until the handler answered or the origin closed its side, possibly forever.
- HTTP/2: the part of a request body that a handler does not read is discarded as soon as the handler drops the request. It used to be kept until the response ended, taking up the receive window that all requests on the connection share, so one upload to an endpoint that ignores it and answers with a long response (an event stream, a large download) could hold up every other upload.
- HTTP/2: a request whose visitor leaves before the origin has answered ends at once. Its task used to wait until the handler answered, however long that took.
- HTTP/2: requests that the `h2` crate rejects as malformed, such as a URL with a raw `<` in its query, no longer add up until the connection closes. After 1,024 of them over the life of a connection, h2 closed it and with it every request in progress.
- HTTP/2: visitors who leave at the same moment, or who send many small WebSocket messages or upload pieces, no longer make the `h2` crate close the connection. Its default limits for both are meant for a connection from one client, and closing it ended every request in progress.

### Performance

- HTTP/2 advertises 1 MiB receive windows per stream and per connection, as cloudflared does, instead of h2's 64 KiB. Request bodies used to arrive at most 64 KiB per round trip to the edge, about 3 MiB/s at a 20 ms round trip.
- HTTP/2 sends a `Body::from_bytes` response body as it is, in pieces as large as the edge's flow-control window allows, instead of copying it through an 8 KiB buffer into a new allocation per piece. Response headers are serialized without an allocation per header.
- QUIC writes the response preamble (signature, version and connect response) together and sends `Body::from_bytes` responses directly, without an intermediate copy buffer.
- Streaming response bodies and WebSocket and TCP streams are copied through a buffer that starts at 8 KiB and doubles up to 64 KiB while reads fill it, so bulk transfers move data in larger pieces while idle streams keep 8 KiB.
- quiche: the connection driver takes up to 16 packets from quiche per lock, hands received datagrams to quiche 16 at a time, no longer asks the operating system for the socket address on every wake, and wakes the stream-accepting task only when a new stream arrives instead of after every packet.
- QUIC edge sockets ask for 7 MiB receive and send buffers, as quic-go (and so cloudflared) does. With the usual 208 KiB default, a burst of packets could overflow the socket before libcfd read it, and the losses slowed transfers. The system may grant less (on Linux, `net.core.rmem_max` and `wmem_max`); `configure_socket` can set other sizes.
- libcfd-rpc sizes the initial Cap’n Proto segment to fit the QUIC connect request or response instead of starting with an 8 KiB allocation. The wire format is unchanged.
- QUIC receive windows grow to cloudflared's limits, 6 MiB per stream and 30 MiB per connection. quinn does not grow its windows, so it now advertises those sizes from the start; it used to advertise 512 KiB and 2 MiB, which held each upload to 512 KiB per round trip to the edge (about 20 MiB/s at a 20 ms round trip). quiche keeps starting at 512 KiB and now grows to the same limits instead of its own 16 MiB and 24 MiB.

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
