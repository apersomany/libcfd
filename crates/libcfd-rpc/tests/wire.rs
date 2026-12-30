use std::io::Cursor;

use libcfd_rpc::quic::{
    ConnectRequest, ConnectResponse, decode_connect_request_bytes, decode_connect_response_bytes,
    encode_connect_request, encode_connect_response,
};
use libcfd_rpc::tunnel::{
    ClientInformation, ConnectionOptions, ConnectionResponse, TunnelAuthentication, TunnelClient,
};
use libcfd_rpc::{ConnectionType, RpcClient, RpcError, rpc_capnp, tunnelrpc_capnp};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::compat::TokioAsyncReadCompatExt as _;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Golden bytes produced by capnp-go v2.18.0 (the wire format cloudflared uses).
const GOLDEN: &[(&str, &str)] = &[
    (
        "bootstrap",
        "000000000500000000000000010001000800000000000000000000000100010000000000000000000000000000000000",
    ),
    (
        "call",
        "000000003000000000000000010001000200000000000000000000000300030001000000000000009754e87fec9516f7000000000000000008000000010001000c0000000000020000000000000000000000000000000000000000000000000004000000010003008900000007000000000000000000000008000000000002001d000000820000002000000001000200050000008200000009000000820000006163636f756e742d7461672d313233000102030405060708090a0b0c0d0e0f10aabbccddeeff001122334455667788990000010000000000040000000000040049000000220000000d0000008200000011000000160000002d0000004a00000031000000620000003031323334353637383961626364656605000000a20000000d000000a2000000616c6c6f775f72656d6f74655f636f6e6669670000000000737570706f72745f646174616772616d5f76320000000000323032362e372e3300000000000000006c696e75782f616d64363400000000000a000001000000000000000001000100",
    ),
    (
        "bootstrap-return",
        "000000000b00000000000000010001000300000000000000000000000200010000000000010000000000000000000000000000000000020003000000000000000100000017000000040000000100010001000000000000000000000000000000",
    ),
    (
        "register-return",
        "0000000012000000000000000100010003000000000000000000000002000100010000000100000000000000000000000000000000000200040000000000010025000000070000000000000001000100010000000000000000000000010002000000000000000000050000008200000009000000220000000102030405060708090a0b0c0d0e0f106c687200000000000000000001000100",
    ),
    (
        "unregister-call",
        "000000000e00000000000000010001000200000000000000000000000300030002000000010000009754e87fec9516f7000000000000000008000000010001000c00000000000200000000000000000000000000000000000000000000000000fcffffff0000000001000000070000000000000001000100",
    ),
    (
        "finish",
        "00000000040000000000000001000100040000000000000000000000010000000100000001000000",
    ),
    (
        "empty-return",
        "0000000009000000000000000100010003000000000000000000000002000100020000000100000000000000000000000000000000000200000000000000000001000000070000000000000001000100",
    ),
    (
        "release",
        "00000000040000000000000001000100060000000000000000000000010000000000000001000000",
    ),
    (
        "connect-request",
        "00000000130000000000000001000200000000000000000005000000c20000000d00000027000000687474703a2f2f6578616d706c652e636f6d2f706174680008000000000002000d0000005a0000001100000022000000110000004a0000001500000062000000487474704d6574686f64000000000000474554000000000048747470486f737400000000000000006578616d706c652e636f6d0000000000",
    ),
    (
        "connect-response",
        "000000001000000000000000000002000000000000000000010000002700000008000000000002000d0000005a000000110000002200000011000000c2000000190000005a000000487474705374617475730000000000003230300000000000487474704865616465723a636f6e74656e742d7479706500746578742f706c61696e000000000000",
    ),
];

fn golden_hex_str(name: &str) -> &'static str {
    GOLDEN
        .iter()
        .find(|(entry_name, _)| *entry_name == name)
        .expect("golden fixture")
        .1
}

fn golden_bytes(name: &str) -> Vec<u8> {
    let hex_string = golden_hex_str(name);
    (0..hex_string.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&hex_string[offset..offset + 2], 16).unwrap())
        .collect()
}

/// Reads one Cap'n Proto framed message as raw wire bytes without decoding or re-encoding.
async fn read_raw_frame(stream: &mut tokio::io::DuplexStream) -> Vec<u8> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header).await.unwrap();
    let segment_count = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize + 1;
    let first_words = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;

    let mut frame = header.to_vec();
    let mut total_words = first_words;
    if segment_count > 1 {
        let header_size = (4 + 4 * segment_count + 7) & !7;
        let mut rest = vec![0u8; header_size - 8];
        stream.read_exact(&mut rest).await.unwrap();
        for index in 1..segment_count {
            let offset = (index - 1) * 4;
            total_words +=
                u32::from_le_bytes(rest[offset..offset + 4].try_into().unwrap()) as usize;
        }
        frame.extend_from_slice(&rest);
    }

    let mut body = vec![0u8; total_words * 8];
    stream.read_exact(&mut body).await.unwrap();
    frame.extend_from_slice(&body);
    frame
}

fn golden_authentication() -> TunnelAuthentication {
    TunnelAuthentication {
        account_tag: "account-tag-123".into(),
        tunnel_secret: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
    }
}

fn golden_options() -> ConnectionOptions {
    ConnectionOptions {
        client: ClientInformation {
            client_identifier: b"0123456789abcdef".to_vec(),
            features: vec!["allow_remote_config".into(), "support_datagram_v2".into()],
            version: "2026.7.3".into(),
            architecture: "linux/amd64".into(),
        },
        origin_local_ip: vec![10, 0, 0, 1],
        replace_existing: false,
        compression_quality: 0,
        number_previous_attempts: 1,
    }
}

#[test]
fn connect_messages_decode_at_any_alignment() {
    let request = golden_bytes("connect-request");
    let response = golden_bytes("connect-response");
    for offset in 0..8 {
        let shifted = |message: &[u8]| [&vec![0u8; offset][..], message].concat();
        decode_connect_request_bytes(&shifted(&request)[offset..]).unwrap();
        decode_connect_response_bytes(&shifted(&response)[offset..]).unwrap();
    }
}

#[tokio::test]
async fn tunnel_client_bootstrap_matches_golden_bytes() {
    let (client_end, mut server_end) = tokio::io::duplex(65536);

    let client = async move {
        let mut client = TunnelClient::new(RpcClient::new(client_end.compat()));
        client.bootstrap().await.unwrap();
    };
    let server = async move {
        let bootstrap = read_raw_frame(&mut server_end).await;
        server_end
            .write_all(&golden_bytes("bootstrap-return"))
            .await
            .unwrap();
        let _finish = read_raw_frame(&mut server_end).await;
        bootstrap
    };

    let ((), bootstrap) = tokio::join!(client, server);
    assert_eq!(hex(&bootstrap), golden_hex_str("bootstrap"));
}

#[tokio::test]
async fn tunnel_client_register_connection_matches_golden_bytes() {
    let (client_end, mut server_end) = tokio::io::duplex(65536);
    let tunnel_id = [
        0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        0x99,
    ];

    let client = async move {
        let mut client = TunnelClient::new(RpcClient::new(client_end.compat()));
        client.bootstrap().await.unwrap();
        client
            .register_connection(golden_authentication(), &tunnel_id, 0, &golden_options())
            .await
            .unwrap()
    };
    let server = async move {
        let _bootstrap = read_raw_frame(&mut server_end).await;
        server_end
            .write_all(&golden_bytes("bootstrap-return"))
            .await
            .unwrap();
        let _bootstrap_finish = read_raw_frame(&mut server_end).await;

        let call = read_raw_frame(&mut server_end).await;
        server_end
            .write_all(&golden_bytes("register-return"))
            .await
            .unwrap();
        let finish = read_raw_frame(&mut server_end).await;
        (call, finish)
    };

    let (response, (call, finish)) = tokio::join!(client, server);
    assert_eq!(hex(&call), golden_hex_str("call"));
    assert_eq!(hex(&finish), golden_hex_str("finish"));

    match response {
        ConnectionResponse::Details(details) => {
            assert_eq!(
                details.uuid,
                &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
            );
            assert_eq!(details.location_name, "lhr");
            assert!(!details.tunnel_is_remotely_managed);
        }
        other => panic!("expected connection details, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_unregister_and_release_match_golden_bytes() {
    let (client_end, mut server_end) = tokio::io::duplex(65536);

    let client = async move {
        let mut client = TunnelClient::new(RpcClient::new(client_end.compat()));
        client.bootstrap().await.unwrap();
        client
            .register_connection(
                golden_authentication(),
                &[0u8; 16],
                0,
                &ConnectionOptions::default(),
            )
            .await
            .unwrap();
        client.unregister_connection().await.unwrap();
        let _stream = client.close().await.unwrap();
    };
    let server = async move {
        let _bootstrap = read_raw_frame(&mut server_end).await;
        server_end
            .write_all(&golden_bytes("bootstrap-return"))
            .await
            .unwrap();
        let _finish_0 = read_raw_frame(&mut server_end).await;

        let _register = read_raw_frame(&mut server_end).await;
        server_end
            .write_all(&golden_bytes("register-return"))
            .await
            .unwrap();
        let _finish_1 = read_raw_frame(&mut server_end).await;

        let unregister = read_raw_frame(&mut server_end).await;
        server_end
            .write_all(&golden_bytes("empty-return"))
            .await
            .unwrap();
        let _finish_2 = read_raw_frame(&mut server_end).await;

        let release = read_raw_frame(&mut server_end).await;
        (unregister, release)
    };

    let ((), (unregister, release)) = tokio::join!(client, server);
    assert_eq!(hex(&unregister), golden_hex_str("unregister-call"));
    assert_eq!(hex(&release), golden_hex_str("release"));
}

#[test]
fn connect_request_matches_golden_bytes() {
    let request = ConnectRequest {
        destination: "http://example.com/path".into(),
        connection_type: ConnectionType::Http,
        metadata: vec![
            ("HttpMethod".into(), "GET".into()),
            ("HttpHost".into(), "example.com".into()),
        ],
    };
    assert_eq!(
        hex(&encode_connect_request(&request)),
        golden_hex_str("connect-request")
    );

    let decoded = decode_connect_request_bytes(&golden_bytes("connect-request")).unwrap();
    assert_eq!(decoded.destination, request.destination);
    assert_eq!(decoded.connection_type, request.connection_type);
    assert_eq!(decoded.metadata, request.metadata);
}

#[test]
fn connect_response_matches_golden_bytes() {
    let response = ConnectResponse {
        error: String::new(),
        metadata: vec![
            ("HttpStatus".into(), "200".into()),
            ("HttpHeader:content-type".into(), "text/plain".into()),
        ],
    };
    assert_eq!(
        hex(&encode_connect_response(&response)),
        golden_hex_str("connect-response")
    );

    let decoded = decode_connect_response_bytes(&golden_bytes("connect-response")).unwrap();
    assert_eq!(decoded.error, "");
    assert_eq!(decoded.metadata, response.metadata);
}

#[test]
fn connect_messages_fit_in_one_segment() {
    // Header names and values of every length up to a few words, and an error.
    let metadata: Vec<(String, String)> = (0..40)
        .map(|index| {
            (
                format!("HttpHeader:{}", "k".repeat(index)),
                "v".repeat(index * 3),
            )
        })
        .collect();
    let response = ConnectResponse {
        error: "e".repeat(37),
        metadata: metadata.clone(),
    };
    let request = ConnectRequest {
        destination: format!("http://example.com/{}", "p".repeat(99)),
        connection_type: ConnectionType::Http,
        metadata,
    };
    for bytes in [
        encode_connect_response(&response),
        encode_connect_request(&request),
    ] {
        assert_eq!(
            &bytes[..4],
            &[0, 0, 0, 0],
            "the message used more than one segment"
        );
    }
    assert_eq!(
        decode_connect_response_bytes(&encode_connect_response(&response))
            .unwrap()
            .metadata,
        response.metadata
    );
}

#[tokio::test]
async fn read_message_round_trips_framed_message() {
    let (mut writer_half, reader_half) = tokio::io::duplex(4096);
    let mut reader_half = reader_half.compat();
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut bootstrap = root.init_bootstrap();
    bootstrap.set_question_id(7);
    let bytes = capnp::serialize::write_message_to_words(&message);
    writer_half.write_all(&bytes).await.unwrap();

    let reader = libcfd_rpc::io::read_message(&mut reader_half)
        .await
        .unwrap();
    let root = reader.get_root::<rpc_capnp::message::Reader>().unwrap();
    match root.reborrow().which().unwrap() {
        rpc_capnp::message::Bootstrap(bootstrap) => {
            assert_eq!(bootstrap.unwrap().get_question_id(), 7);
        }
        _ => panic!("expected bootstrap"),
    }
}

#[tokio::test]
async fn read_message_rejects_oversized_segment() {
    // Exceeds capnp-go's 64 MiB (8M words) defaultDecodeLimit.
    let mut bytes = vec![0u8; 8];
    bytes[4..8].copy_from_slice(&((8 * 1024 * 1024 + 1) as u32).to_le_bytes());
    let mut stream = Cursor::new(bytes).compat();
    match libcfd_rpc::io::read_message(&mut stream).await {
        Err(RpcError::Protocol(_)) => {}
        Err(error) => panic!("expected protocol error, got {error}"),
        Ok(_) => panic!("expected protocol error, got a message"),
    }
}

#[tokio::test]
async fn read_message_rejects_segment_count_wraparound() {
    // Wire count is (segment_count - 1); u32::MAX wraps to 0.
    let mut bytes = vec![0u8; 8];
    bytes[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut stream = Cursor::new(bytes).compat();
    match libcfd_rpc::io::read_message(&mut stream).await {
        Err(RpcError::Protocol(_)) => {}
        Err(error) => panic!("expected protocol error, got {error}"),
        Ok(_) => panic!("expected protocol error, got a message"),
    }
}

#[tokio::test]
async fn read_message_rejects_too_many_segments() {
    // Wire count 512 means 513 segments, above the 512 limit.
    let mut bytes = vec![0u8; 8];
    bytes[0..4].copy_from_slice(&512u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
    let mut stream = Cursor::new(bytes).compat();
    match libcfd_rpc::io::read_message(&mut stream).await {
        Err(RpcError::Protocol(_)) => {}
        Err(error) => panic!("expected protocol error, got {error}"),
        Ok(_) => panic!("expected protocol error, got a message"),
    }
}

#[tokio::test]
async fn read_message_handles_tiny_buffer_reads() {
    // 1-byte duplex forces every poll_read to yield at most one byte.
    let (mut writer_half, reader_half) = tokio::io::duplex(1);
    let mut reader_half = reader_half.compat();
    let bytes = golden_bytes("bootstrap");
    let writer = tokio::spawn(async move {
        writer_half.write_all(&bytes).await.unwrap();
    });

    let reader = libcfd_rpc::io::read_message(&mut reader_half)
        .await
        .unwrap();
    let root = reader.get_root::<rpc_capnp::message::Reader>().unwrap();
    match root.reborrow().which().unwrap() {
        rpc_capnp::message::Bootstrap(bootstrap) => {
            assert_eq!(bootstrap.unwrap().get_question_id(), 0);
        }
        _ => panic!("expected bootstrap"),
    }
    writer.await.unwrap();
}

#[tokio::test]
async fn read_message_round_trips_multi_segment_message() {
    // Small initial segment forces capnp to allocate at least two segments.
    let allocator = capnp::message::HeapAllocator::new().first_segment_words(8);
    let mut message = capnp::message::Builder::new(allocator);
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut call = root.init_call();
    call.set_question_id(9);
    let mut payload = call.reborrow().init_params();
    let mut parameters = payload
        .reborrow()
        .init_content()
        .init_as::<tunnelrpc_capnp::registration_server::register_connection_params::Builder>(
    );
    let mut authentication = parameters.reborrow().init_auth();
    authentication.set_account_tag("a".repeat(200));
    authentication.set_tunnel_secret(&[7u8; 32]);
    payload.reborrow().init_cap_table(0);

    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).unwrap();
    assert!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()) >= 1);
    assert!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()) > 0);

    let mut stream = Cursor::new(bytes).compat();
    let reader = libcfd_rpc::io::read_message(&mut stream).await.unwrap();
    let root = reader.get_root::<rpc_capnp::message::Reader>().unwrap();
    match root.reborrow().which().unwrap() {
        rpc_capnp::message::Call(call) => {
            let call = call.unwrap();
            assert_eq!(call.get_question_id(), 9);
            let parameters = call
                .get_params()
                .unwrap()
                .get_content()
                .get_as::<tunnelrpc_capnp::registration_server::register_connection_params::Reader<'_>>(
                )
                .unwrap();
            let authentication = parameters.get_auth().unwrap();
            assert_eq!(
                authentication.get_account_tag().unwrap().to_str().unwrap(),
                &"a".repeat(200)
            );
            assert_eq!(authentication.get_tunnel_secret().unwrap(), &[7u8; 32]);
        }
        _ => panic!("expected call"),
    }
}

#[tokio::test]
async fn read_message_truncated_header_yields_eof() {
    let mut stream = Cursor::new(0u32.to_le_bytes().to_vec()).compat();
    match libcfd_rpc::io::read_message(&mut stream).await {
        Err(RpcError::Eof) => {}
        Err(error) => panic!("expected eof, got {error}"),
        Ok(_) => panic!("expected eof, got a message"),
    }
}

#[tokio::test]
async fn read_message_truncated_body_yields_eof() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&[0xab, 0xcd]);
    let mut stream = Cursor::new(bytes).compat();
    match libcfd_rpc::io::read_message(&mut stream).await {
        Err(RpcError::Eof) => {}
        Err(error) => panic!("expected eof, got {error}"),
        Ok(_) => panic!("expected eof, got a message"),
    }
}

#[tokio::test]
async fn read_message_rejects_corrupt_segment_count() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&4u32.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 8]);
    let mut stream = Cursor::new(bytes).compat();
    match libcfd_rpc::io::read_message(&mut stream).await {
        Err(RpcError::Eof) => {}
        Err(error) => panic!("expected eof, got {error}"),
        Ok(_) => panic!("expected eof, got a message"),
    }
}
