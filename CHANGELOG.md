## 0.4.0

- Removed `From<boring::error::ErrorStack>`, `From<quiche::Error>`, and `From<h2::Error>` implementations from `libcfd::Error` and `libcfd::edge::Error`; convert those dependency errors explicitly instead.
- Removed `From<String>` for `libcfd::Error`; use responder `.fail(...)` methods or construct `libcfd::Error::Origin(libcfd::origin::Error::Handler(...))` directly.
- Marked `libcfd::Error`, `libcfd::edge::Error`, `libcfd::tunnel::Error`, `libcfd::origin::Error`, `libcfd_rpc::RpcError`, and `libcfd_rpc::RegistrationFailure` as `#[non_exhaustive]`; `match` expressions on these enums now require a wildcard arm.
- Renamed `RunOptions::ca_cert_pem` and `EdgeOptions::ca_cert_pem` to `ca_certificate_pem`.
- Renamed `QuickTunnel::secret` to `tunnel_secret` while keeping the JSON wire key `"secret"`.
- Renamed `libcfd_rpc::ClientInformation::arch` to `architecture` and `libcfd_rpc::TunnelAuth` to `TunnelAuthentication`.
- Changed `libcfd_rpc::quic::encode_connect_request` and `libcfd_rpc::quic::encode_connect_response` to return `Vec<u8>` instead of `Result<capnp::message::Builder<_>, _>`, and removed `libcfd_rpc::quic::write_connect_request` and `libcfd_rpc::quic::read_connect_response`; write or decode framed bytes via `libcfd_rpc::io` and `decode_connect_response_bytes` when needed.
