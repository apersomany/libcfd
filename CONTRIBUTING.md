# Contributing

## Repository layout

| Path | Contents |
|---|---|
| `crates/libcfd` | Public tunnel, edge and origin APIs, examples, and tests |
| `crates/libcfd-rpc` | Cap'n Proto schemas, pregenerated bindings, and the registration RPC client |
| `research/` | Protocol notes and a read-only `cloudflared` reference checkout (git submodule) |

[AGENTS.md](AGENTS.md) lists the design constraints that every change must follow.

## Development environment

The Nix flake provides the Rust toolchain, the Cap'n Proto compiler, and the native dependencies for both QUIC backends:

```sh
nix develop
```

Without Nix you need a stable Rust toolchain and a C compiler. You also need cmake and libclang for `quic-edge-quiche`. The `capnp` compiler is optional: without it, `libcfd-rpc` uses the committed bindings in `pregenerated/`. After changing a schema, regenerate them with:

```sh
LIBCFD_UPDATE_PREGENERATED=1 cargo build -p libcfd-rpc
```

## Validation

CI runs exactly this:

```sh
nix flake check -L
```

It runs a secret-hygiene scan, the checks below, and a default-features `cargo check`. To iterate locally inside `nix develop`, run:

```sh
cargo fmt --all --check
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

The offline suite needs no network or credentials. `--all-features` selects the quiche QUIC backend; the default-features check covers quinn.

## Live tests

The `live` test target (`crates/libcfd/tests/live`) runs against the real Cloudflare edge and creates tunnels. Its tests are `#[ignore]`d, so you have to run them explicitly, one thread at a time:

```sh
# Quick tunnels (HTTP, WebSocket over quinn; HTTP over HTTP/2)
cargo test -p libcfd --test live quick:: -- --ignored --test-threads=1

# Named tunnels; requires NAMED_TUNNEL_TOKEN in the environment
cargo test -p libcfd --test live named:: -- --ignored --test-threads=1

# quiche backend (quick:: or named::)
cargo test -p libcfd --test live --features quic-edge-quiche \
  quick::live_quick_quic_quiche_serves_http -- --ignored --exact --test-threads=1
```

Named tests require a remotely managed tunnel with routed ingress hostnames. The WebSocket and TCP tests also need matching ingress rules. Missing prerequisites make a test fail; it is not skipped.

Live tests keep their state in `~/.cache/libcfd/live/` (or `$XDG_CACHE_HOME/libcfd/live/`; set `LIBCFD_LIVE_STATE` to use another directory). Every checkout and worktree shares it. It holds real secrets, so never share its contents.

All quick-tunnel tests reuse one cached tunnel. The cache is replaced when the edge rejects the tunnel or when the tunnel has not connected for ten minutes, since the edge deletes idle quick tunnels. If the edge can't be reached, the test fails after a minute with a message about port 7844 and the cache is kept. Set `LIBCFD_LIVE_FRESH=1` to start with a new tunnel. When the quick tunnel API rate-limits you (HTTP 429), the tests stop asking it for 15 minutes; delete `quick_tunnel_cooldown` in the state directory to retry sooner.

If this network cannot reach the edge on port 7844 but a VPN interface can, set `LIBCFD_LIVE_BIND_DEVICE` to that interface (Linux only). libcfd's sockets are then bound to it through `EdgeOptions::configure_socket`.

Set `RUST_LOG` to control test log output.

## API documentation

```sh
cargo doc --workspace --all-features --no-deps --open
```
