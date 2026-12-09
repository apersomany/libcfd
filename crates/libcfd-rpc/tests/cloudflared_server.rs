//! Server-side `CloudflaredServer` RPC dispatch: bootstrap, configuration
//! updates, UDP session registration/unregistration, and unknown methods.

use std::future::Future;
use std::sync::Mutex;

use libcfd_rpc::cloudflared::{
    CONFIGURATION_MANAGER_INTERFACE_ID, CloudflaredHandler, RegisterUdpSessionResponse,
    SESSION_MANAGER_INTERFACE_ID, UpdateConfigurationResponse, serve_cloudflared,
};
use libcfd_rpc::{RpcClient, RpcError, tunnelrpc_capnp};

mod common;
use common::{CompatDuplex, duplex_streams};

#[derive(Debug, PartialEq, Eq)]
struct RegisteredUdpSession {
    session_id: [u8; 16],
    destination_ip: Vec<u8>,
    destination_port: u16,
}

#[derive(Default)]
struct RecordingHandler {
    configurations: Mutex<Vec<(i32, Vec<u8>)>>,
    registered_udp: Mutex<Vec<RegisteredUdpSession>>,
    unregistered_udp: Mutex<Vec<([u8; 16], String)>>,
    config_error: String,
    register_udp_response: Option<RegisterUdpSessionResponse>,
}

impl CloudflaredHandler for RecordingHandler {
    fn update_configuration(
        &self,
        version: i32,
        configuration: &[u8],
    ) -> UpdateConfigurationResponse {
        self.configurations
            .lock()
            .unwrap()
            .push((version, configuration.to_vec()));
        UpdateConfigurationResponse {
            latest_applied_version: version,
            error: self.config_error.clone(),
        }
    }

    fn register_udp_session(
        &self,
        session_identifier: &[u8; 16],
        destination_ip: &[u8],
        destination_port: u16,
    ) -> RegisterUdpSessionResponse {
        self.registered_udp
            .lock()
            .unwrap()
            .push(RegisteredUdpSession {
                session_id: *session_identifier,
                destination_ip: destination_ip.to_vec(),
                destination_port,
            });
        match &self.register_udp_response {
            Some(response) => response.clone(),
            None => RegisterUdpSessionResponse {
                error: "UDP sessions are not supported".into(),
                spans: Vec::new(),
            },
        }
    }

    fn unregister_udp_session(&self, session_identifier: &[u8; 16], message: &str) {
        self.unregistered_udp
            .lock()
            .unwrap()
            .push((*session_identifier, message.to_string()));
    }
}

async fn run_against_server<T, F, ClientFuture>(handler: &RecordingHandler, exercise: F) -> T
where
    F: FnOnce(RpcClient<CompatDuplex>) -> ClientFuture,
    ClientFuture: Future<Output = T>,
{
    let (client_end, mut server_end) = duplex_streams();
    let client = RpcClient::new(client_end);
    let (result, server_result) = tokio::join!(
        exercise(client),
        serve_cloudflared(&mut server_end, handler)
    );
    server_result.unwrap();
    result
}

#[tokio::test]
async fn serve_cloudflared_answers_bootstrap() {
    let handler = RecordingHandler::default();
    let capability =
        run_against_server(
            &handler,
            |mut rpc| async move { rpc.bootstrap().await.unwrap() },
        )
        .await;
    assert_eq!(capability, 0);
}

#[tokio::test]
async fn serve_cloudflared_dispatches_update_configuration() {
    let handler = RecordingHandler {
        config_error: "invalid rule".into(),
        ..RecordingHandler::default()
    };
    let payload_bytes = br#"{"ingress":[{"service":"http_status:404"}]}"#.to_vec();
    let expected_payload = payload_bytes.clone();

    let (applied_version, error) = run_against_server(&handler, |mut rpc| async move {
        let capability = rpc.bootstrap().await.unwrap();
        rpc.call(
            capability,
            CONFIGURATION_MANAGER_INTERFACE_ID,
            0,
            move |payload| {
                let mut parameters = payload.reborrow().init_content().init_as::<
                    tunnelrpc_capnp::configuration_manager::update_configuration_params::Builder,
                >();
                parameters.set_version(7);
                parameters.set_config(&payload_bytes);
                payload.reborrow().init_cap_table(0);
                Ok(())
            },
            |results| {
                let response = results
                    .get_content()
                    .get_as::<tunnelrpc_capnp::configuration_manager::update_configuration_results::Reader<'_>>()?
                    .get_result()?;
                Ok((
                    response.get_latest_applied_version(),
                    response.get_err()?.to_str()?.to_string(),
                ))
            },
        )
        .await
        .unwrap()
    })
    .await;

    assert_eq!(applied_version, 7);
    assert_eq!(error, "invalid rule");
    assert_eq!(
        handler.configurations.lock().unwrap().as_slice(),
        &[(7, expected_payload)]
    );
}

#[tokio::test]
async fn serve_cloudflared_dispatches_register_udp_session() {
    let handler = RecordingHandler {
        register_udp_response: Some(RegisterUdpSessionResponse {
            error: "unsupported".into(),
            spans: vec![0xaa, 0xbb],
        }),
        ..RecordingHandler::default()
    };
    let session_id = [0x11; 16];
    let destination_ip = vec![127, 0, 0, 1];
    let expected_ip = destination_ip.clone();

    let (error, spans) = run_against_server(&handler, |mut rpc| async move {
        let capability = rpc.bootstrap().await.unwrap();
        rpc.call(
            capability,
            SESSION_MANAGER_INTERFACE_ID,
            0,
            move |payload| {
                let mut parameters = payload.reborrow().init_content().init_as::<
                    tunnelrpc_capnp::session_manager::register_udp_session_params::Builder,
                >();
                parameters.set_session_id(&session_id);
                parameters.set_dst_ip(&destination_ip);
                parameters.set_dst_port(5353);
                payload.reborrow().init_cap_table(0);
                Ok(())
            },
            |results| {
                let response = results
                    .get_content()
                    .get_as::<tunnelrpc_capnp::session_manager::register_udp_session_results::Reader<'_>>()?
                    .get_result()?;
                Ok((
                    response.get_err()?.to_str()?.to_string(),
                    response.get_spans()?.to_vec(),
                ))
            },
        )
        .await
        .unwrap()
    })
    .await;

    assert_eq!(error, "unsupported");
    assert_eq!(spans, vec![0xaa, 0xbb]);
    assert_eq!(
        handler.registered_udp.lock().unwrap().as_slice(),
        &[RegisteredUdpSession {
            session_id,
            destination_ip: expected_ip,
            destination_port: 5353,
        }]
    );
}

#[tokio::test]
async fn serve_cloudflared_dispatches_unregister_udp_session() {
    let handler = RecordingHandler::default();
    let expected_session = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc,
        0xfe,
    ];

    run_against_server(&handler, |mut rpc| async move {
        let capability = rpc.bootstrap().await.unwrap();
        rpc.call(
            capability,
            SESSION_MANAGER_INTERFACE_ID,
            1,
            move |payload| {
                let mut parameters = payload.reborrow().init_content().init_as::<
                    tunnelrpc_capnp::session_manager::unregister_udp_session_params::Builder,
                >();
                parameters.set_session_id(&expected_session);
                parameters.set_message("session closed");
                payload.reborrow().init_cap_table(0);
                Ok(())
            },
            |_results| Ok(()),
        )
        .await
        .unwrap();
    })
    .await;

    assert_eq!(
        handler.unregistered_udp.lock().unwrap().as_slice(),
        &[(expected_session, "session closed".to_string())]
    );
}

#[tokio::test]
async fn serve_cloudflared_rejects_unknown_method_with_exception() {
    let handler = RecordingHandler::default();

    let result = run_against_server(&handler, |mut rpc| async move {
        let capability = rpc.bootstrap().await.unwrap();
        rpc.call(
            capability,
            0xdead_beef_cafe_babe,
            99,
            |payload| {
                payload.reborrow().init_cap_table(0);
                Ok(())
            },
            |_results| Ok(()),
        )
        .await
    })
    .await;

    match result {
        Err(RpcError::RemoteCall(reason)) => assert_eq!(reason, "unimplemented"),
        other => panic!("expected remote call exception, got {other:?}"),
    }
}
