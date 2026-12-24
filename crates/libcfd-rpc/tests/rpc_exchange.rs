//! Registration lifecycle over an in-memory stream: bootstrap, register
//! (success, rejection, exceptions, protocol errors, EOF), unregister,
//! and capability release on close.

use std::future::Future;

use libcfd_rpc::tunnel::{
    ClientInformation, ConnectionOptions, ConnectionResponse, RegistrationFailure,
    TunnelAuthentication, TunnelClient,
};
use libcfd_rpc::{RpcClient, RpcError};
use tokio::io::AsyncReadExt as _;
use tokio_util::compat::TokioAsyncReadCompatExt as _;

mod common;
use common::{
    BootstrapReply, CallReply, CompatDuplex, MockObservation, MockScript, Received, duplex_streams,
    serve_mock,
};

fn authentication() -> TunnelAuthentication {
    TunnelAuthentication {
        account_tag: "account-tag-123".into(),
        tunnel_secret: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
    }
}

fn options() -> ConnectionOptions {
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

async fn run_exchange<T, F, ClientFuture>(script: MockScript, exercise: F) -> (T, MockObservation)
where
    F: FnOnce(TunnelClient<CompatDuplex>) -> ClientFuture,
    ClientFuture: Future<Output = T>,
{
    let (client_stream, server_stream) = duplex_streams();
    let client = TunnelClient::new(RpcClient::new(client_stream));
    tokio::join!(exercise(client), serve_mock(server_stream, script))
}

async fn register_with_script(script: MockScript) -> Result<ConnectionResponse, RpcError> {
    let (result, _) = run_exchange(script, |mut client| async move {
        client.bootstrap().await.unwrap();
        client
            .register_connection(
                authentication(),
                &[0u8; 16],
                0,
                &ConnectionOptions::default(),
            )
            .await
    })
    .await;
    result
}

#[tokio::test]
async fn tunnel_client_registers_with_mock_edge() {
    let (response, observation) = run_exchange(MockScript::default(), |mut client| async move {
        client.bootstrap().await.unwrap();
        client
            .register_connection(
                authentication(),
                &(0..16).collect::<Vec<u8>>(),
                0,
                &options(),
            )
            .await
            .unwrap()
    })
    .await;

    match response {
        ConnectionResponse::Details(details) => {
            assert_eq!(details.uuid, (1..=16).collect::<Vec<u8>>());
            assert_eq!(details.location_name, "lhr");
            assert!(!details.tunnel_is_remotely_managed);
        }
        other => panic!("expected connection details, got {other:?}"),
    }

    assert_eq!(
        observation.received,
        vec![
            Received::Bootstrap,
            Received::Finish { question_id: 0 },
            Received::Call {
                interface_id: 0xf71695ec7fe85497,
                method_id: 0,
            },
            Received::Finish { question_id: 1 },
        ]
    );

    let decoded = observation
        .register
        .expect("mock server decoded register parameters");
    assert_eq!(decoded.account_tag, "account-tag-123");
    assert_eq!(
        decoded.tunnel_secret,
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
    assert_eq!(decoded.tunnel_identifier, (0..16).collect::<Vec<u8>>());
    assert_eq!(decoded.connection_index, 0);
    assert_eq!(
        decoded.options.client.client_identifier,
        b"0123456789abcdef"
    );
    assert_eq!(
        decoded.options.client.features,
        vec!["allow_remote_config", "support_datagram_v2"]
    );
    assert_eq!(decoded.options.client.version, "2026.7.3");
    assert_eq!(decoded.options.client.architecture, "linux/amd64");
    assert_eq!(decoded.options.origin_local_ip, vec![10, 0, 0, 1]);
    assert!(!decoded.options.replace_existing);
    assert_eq!(decoded.options.compression_quality, 0);
    assert_eq!(decoded.options.number_previous_attempts, 1);
}

#[tokio::test]
async fn messages_leave_a_buffered_stream_at_once() {
    let (client_half, mut server_half) = tokio::io::duplex(65536);
    let mut stream = tokio::io::BufStream::new(client_half).compat();
    libcfd_rpc::io::write_raw(&mut stream, b"message")
        .await
        .unwrap();

    let mut received = [0u8; 7];
    tokio::select! {
        biased;
        read = server_half.read_exact(&mut received) => { read.unwrap(); }
        _ = std::future::ready(()) => panic!("the message stayed in the buffer"),
    }
    assert_eq!(&received, b"message");
}

#[tokio::test]
async fn tunnel_client_permanent_registration_failure_is_typed() {
    let response = register_with_script(MockScript::with_call(CallReply::RegisterError {
        cause: "EDUPCONN".into(),
        retry_after: 0,
        should_retry: false,
    }))
    .await
    .unwrap();

    match response.into_result().unwrap_err() {
        RegistrationFailure::Permanent(cause) => assert_eq!(cause, "EDUPCONN"),
        other => panic!("expected permanent EDUPCONN, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_retryable_registration_failure_is_typed() {
    let response = register_with_script(MockScript::with_call(CallReply::RegisterError {
        cause: "UPSTREAM".into(),
        retry_after: 5_000_000_000,
        should_retry: true,
    }))
    .await
    .unwrap();

    match response.into_result().unwrap_err() {
        RegistrationFailure::Retryable { cause, retry_after } => {
            assert_eq!(cause, "UPSTREAM");
            assert_eq!(retry_after, 5_000_000_000);
        }
        other => panic!("expected retryable UPSTREAM, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_remote_exception_becomes_typed_error() {
    let result =
        register_with_script(MockScript::with_call(CallReply::Exception("boom".into()))).await;
    match result {
        Err(RpcError::RemoteCall(reason)) => assert_eq!(reason, "boom"),
        other => panic!("expected remote call error, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_bootstrap_exception_becomes_typed_error() {
    let (result, _) = run_exchange(
        MockScript::with_bootstrap(BootstrapReply::Exception("denied".into())),
        |mut client| async move { client.bootstrap().await },
    )
    .await;

    match result {
        Err(RpcError::RemoteCall(reason)) => assert_eq!(reason, "denied"),
        other => panic!("expected remote call error, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_wrong_answer_identifier_fails_safely() {
    let result = register_with_script(MockScript::with_call(CallReply::WrongAnswerId)).await;
    match result {
        Err(RpcError::Protocol(message)) => {
            assert!(
                message.contains("answer id"),
                "unexpected message {message}"
            );
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_unexpected_message_kind_fails_safely() {
    let result = register_with_script(MockScript::with_call(CallReply::UnexpectedKind)).await;
    match result {
        Err(RpcError::Protocol(message)) => {
            assert!(
                message.contains("expected return"),
                "unexpected message {message}"
            );
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_garbage_after_bootstrap_fails_safely() {
    let result = register_with_script(MockScript::with_call(CallReply::RawAndClose(vec![
        0xff;
        32
    ])))
    .await;
    match result {
        Err(RpcError::Protocol(_)) => {}
        other => panic!("expected protocol error, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_eof_after_bootstrap_fails_safely() {
    let result = register_with_script(MockScript::with_call(CallReply::Close)).await;
    match result {
        Err(RpcError::Eof) => {}
        other => panic!("expected eof, got {other:?}"),
    }
}

#[tokio::test]
async fn tunnel_client_unregisters_with_mock_edge() {
    let (result, observation) = run_exchange(MockScript::default(), |mut client| async move {
        client.bootstrap().await.unwrap();
        client.unregister_connection().await
    })
    .await;

    result.expect("unregister should succeed");
    assert_eq!(
        observation.received,
        vec![
            Received::Bootstrap,
            Received::Finish { question_id: 0 },
            Received::Call {
                interface_id: 0xf71695ec7fe85497,
                method_id: 1,
            },
            Received::Finish { question_id: 1 },
        ]
    );
}

#[tokio::test]
async fn tunnel_client_close_releases_bootstrap_capability() {
    let (_, observation) = run_exchange(MockScript::stop_on_release(), |mut client| async move {
        client.bootstrap().await.unwrap();
        let stream = client.close().await.unwrap();
        drop(stream);
    })
    .await;

    assert_eq!(
        observation.received,
        vec![
            Received::Bootstrap,
            Received::Finish { question_id: 0 },
            Received::Release,
        ]
    );
}

#[tokio::test]
async fn tunnel_client_into_inner_skips_release() {
    let (_, observation) = run_exchange(MockScript::stop_on_release(), |mut client| async move {
        client.bootstrap().await.unwrap();
        let stream = client.into_inner().into_inner();
        drop(stream);
    })
    .await;

    assert_eq!(
        observation.received,
        vec![Received::Bootstrap, Received::Finish { question_id: 0 }]
    );
}

#[test]
fn rpc_and_typed_client_futures_are_send() {
    fn assert_send<T: Send>(_: T) {}
    let (stream, _peer) = duplex_streams();
    let mut rpc = RpcClient::new(stream);
    assert_send(rpc.bootstrap());
    let fill_data = String::from("owned fill capture");
    let decoded_data = String::from("owned decoded value");
    assert_send(rpc.call(
        0,
        0,
        0,
        move |_payload| {
            drop(fill_data);
            Ok(())
        },
        move |_payload| Ok(decoded_data),
    ));
    let mut client = TunnelClient::new(rpc);
    assert_send(client.bootstrap());
    assert_send(client.register_connection(authentication(), &[0; 16], 0, &options()));
    assert_send(client.unregister_connection());
    assert_send(client.update_local_configuration(b"{}"));
    assert_send(client.close());
}

#[test]
fn tunnel_authentication_debug_omits_secret() {
    let credentials = authentication();
    let debug = format!("{credentials:?}");
    assert!(debug.contains("account-tag-123"));
    assert!(!debug.contains(&format!("{:?}", credentials.tunnel_secret)));
    assert!(!debug.contains("AQIDBAUGBwgJCgsMDQ4PEA=="));
}
