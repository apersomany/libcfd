## 0.4.0

- Removed `From<boring::error::ErrorStack>`, `From<quiche::Error>`, and `From<h2::Error>` implementations from `libcfd::Error` and `libcfd::edge::Error`. Convert those dependency errors explicitly instead of relying on `From` conversions into `libcfd` error types.
- Removed `From<String>` for `libcfd::Error`. Use responder `.fail(...)` methods or construct `libcfd::Error::Origin(libcfd::origin::Error::Handler(...))` explicitly.
- Marked `libcfd::Error`, `libcfd::edge::Error`, `libcfd::tunnel::Error`, `libcfd::origin::Error`, `libcfd_rpc::RpcError`, and `libcfd_rpc::RegistrationFailure` as `#[non_exhaustive]`. Add a wildcard arm (`_ => ...`) to `match` expressions on these enums.
- Renamed `RunOptions::ca_cert_pem` and `EdgeOptions::ca_cert_pem` to `ca_certificate_pem`. Rename `ca_cert_pem` to `ca_certificate_pem`.
- Renamed `QuickTunnel::secret` to `tunnel_secret` while keeping the JSON wire key `"secret"`. Rename `QuickTunnel::secret` to `QuickTunnel::tunnel_secret`.
- Renamed `libcfd_rpc::ClientInformation::arch` to `architecture` and `libcfd_rpc::TunnelAuth` to `TunnelAuthentication`. Rename `arch` to `architecture` and `TunnelAuth` to `TunnelAuthentication`.
- Changed `libcfd_rpc::quic::encode_connect_request` and `libcfd_rpc::quic::encode_connect_response` to return `Vec<u8>` instead of `Result<capnp::message::Builder<_>, _>`, and removed `libcfd_rpc::quic::write_connect_request` and `libcfd_rpc::quic::read_connect_response`. Use the returned bytes directly from the encoders, and write or decode framed bytes via `libcfd_rpc::io` and `decode_connect_response_bytes` if needed.
