//! Shared test support for the RPC integration tests.

#![allow(dead_code)]

use capnp::traits::ImbueMut;
use libcfd_rpc::{
    rpc_capnp,
    tunnel::{ClientInformation, ConnectionOptions},
    tunnelrpc_capnp,
};
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _};

pub type CompatDuplex = Compat<tokio::io::DuplexStream>;

pub fn duplex_streams() -> (CompatDuplex, CompatDuplex) {
    let (client_half, server_half) = tokio::io::duplex(65536);
    (client_half.compat(), server_half.compat())
}

#[derive(Clone)]
struct StubHook;

impl capnp::private::capability::ClientHook for StubHook {
    fn add_ref(&self) -> Box<dyn capnp::private::capability::ClientHook> {
        Box::new(StubHook)
    }
    fn new_call(
        &self,
        _interface_id: u64,
        _method_id: u16,
        _size_hint: Option<capnp::MessageSize>,
    ) -> capnp::capability::Request<capnp::any_pointer::Owned, capnp::any_pointer::Owned> {
        unimplemented!()
    }
    fn call(
        &self,
        _interface_id: u64,
        _method_id: u16,
        _parameters: Box<dyn capnp::private::capability::ParamsHook>,
        _results: Box<dyn capnp::private::capability::ResultsHook>,
    ) -> capnp::capability::Promise<(), capnp::Error> {
        unimplemented!()
    }
    fn get_brand(&self) -> usize {
        0
    }
    fn get_ptr(&self) -> usize {
        0
    }
    fn get_resolved(&self) -> Option<Box<dyn capnp::private::capability::ClientHook>> {
        None
    }
    fn when_more_resolved(
        &self,
    ) -> Option<
        capnp::capability::Promise<Box<dyn capnp::private::capability::ClientHook>, capnp::Error>,
    > {
        None
    }
    fn when_resolved(&self) -> capnp::capability::Promise<(), capnp::Error> {
        capnp::capability::Promise::ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Bootstrap,
    Call { interface_id: u64, method_id: u16 },
    Finish { question_id: u32 },
    Release,
}

#[derive(Debug)]
pub struct DecodedRegister {
    pub account_tag: String,
    pub tunnel_secret: Vec<u8>,
    pub tunnel_identifier: Vec<u8>,
    pub connection_index: u8,
    pub options: ConnectionOptions,
}

#[derive(Debug, Default)]
pub struct MockObservation {
    pub received: Vec<Received>,
    pub register: Option<DecodedRegister>,
}

pub enum BootstrapReply {
    Capability,
    Exception(String),
}

pub enum CallReply {
    Standard,
    RegisterError {
        cause: String,
        retry_after: i64,
        should_retry: bool,
    },
    Exception(String),
    WrongAnswerId,
    UnexpectedKind,
    RawAndClose(Vec<u8>),
    Close,
}

pub struct MockScript {
    pub bootstrap: BootstrapReply,
    pub call: CallReply,
    pub stop_on_release: bool,
}

impl Default for MockScript {
    fn default() -> Self {
        Self {
            bootstrap: BootstrapReply::Capability,
            call: CallReply::Standard,
            stop_on_release: false,
        }
    }
}

impl MockScript {
    pub fn with_call(call: CallReply) -> Self {
        Self {
            call,
            ..Self::default()
        }
    }

    pub fn with_bootstrap(bootstrap: BootstrapReply) -> Self {
        Self {
            bootstrap,
            ..Self::default()
        }
    }

    pub fn stop_on_release() -> Self {
        Self {
            stop_on_release: true,
            ..Self::default()
        }
    }
}

pub fn build_bootstrap_return(answer_id: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let mut capability_table: capnp::private::layout::CapTable = Vec::new();
    let mut root = message.init_root::<rpc_capnp::message::Builder>();
    root.imbue_mut(&mut capability_table);
    let mut return_message = root.init_return();
    return_message.set_answer_id(answer_id);
    return_message.set_release_param_caps(false);
    let mut results = return_message.init_results();
    let mut content = results.reborrow().init_content();
    content.set_as_capability(Box::new(StubHook));
    let mut capability_descriptors = results.init_cap_table(1);
    capability_descriptors
        .reborrow()
        .get(0)
        .set_sender_hosted(0);
    capnp::serialize::write_message_to_words(&message)
}

pub fn build_register_return(answer_id: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut return_message = root.init_return();
    return_message.set_answer_id(answer_id);
    return_message.set_release_param_caps(false);
    let mut results = return_message.init_results();
    let mut register_results = results
        .reborrow()
        .init_content()
        .init_as::<tunnelrpc_capnp::registration_server::register_connection_results::Builder>(
    );
    let mut connection_response = register_results.reborrow().init_result();
    let mut connection_details = connection_response
        .reborrow()
        .init_result()
        .init_connection_details();
    connection_details.set_uuid(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    connection_details.set_location_name("lhr");
    connection_details.set_tunnel_is_remotely_managed(false);
    results.reborrow().init_cap_table(0);
    capnp::serialize::write_message_to_words(&message)
}

pub fn build_register_error_return(
    answer_id: u32,
    cause: &str,
    retry_after: i64,
    should_retry: bool,
) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut return_message = root.init_return();
    return_message.set_answer_id(answer_id);
    return_message.set_release_param_caps(false);
    let mut results = return_message.init_results();
    let mut register_results = results
        .reborrow()
        .init_content()
        .init_as::<tunnelrpc_capnp::registration_server::register_connection_results::Builder>(
    );
    let mut connection_response = register_results.reborrow().init_result();
    let mut error = connection_response.reborrow().init_result().init_error();
    error.set_cause(cause);
    error.set_retry_after(retry_after);
    error.set_should_retry(should_retry);
    results.reborrow().init_cap_table(0);
    capnp::serialize::write_message_to_words(&message)
}

/// Tells the caller that a promised capability is now the sender's `capability`.
pub fn build_resolve(promise_id: u32, capability: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut resolve = root.init_resolve();
    resolve.set_promise_id(promise_id);
    resolve.init_cap().set_sender_hosted(capability);
    capnp::serialize::write_message_to_words(&message)
}

/// Answers each call or bootstrap with the next of `replies`, then closes the
/// stream at once.
pub async fn serve_replies<S: libcfd_rpc::AsyncStream + Unpin>(
    mut stream: S,
    replies: impl IntoIterator<Item = Vec<u8>>,
) {
    for reply in replies {
        loop {
            let reader = libcfd_rpc::io::read_message(&mut stream).await.unwrap();
            let root = reader.get_root::<rpc_capnp::message::Reader>().unwrap();
            if !matches!(root.which().unwrap(), rpc_capnp::message::Finish(_)) {
                break;
            }
        }
        libcfd_rpc::io::write_raw(&mut stream, &reply)
            .await
            .unwrap();
    }
}

pub fn build_empty_return(answer_id: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut return_message = root.init_return();
    return_message.set_answer_id(answer_id);
    return_message.set_release_param_caps(false);
    let mut results = return_message.init_results();
    results.reborrow().init_cap_table(0);
    capnp::serialize::write_message_to_words(&message)
}

pub fn build_exception_return(answer_id: u32, reason: &str) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut return_message = root.init_return();
    return_message.set_answer_id(answer_id);
    let mut exception = return_message.init_exception();
    exception.set_reason(reason);
    exception.set_type(rpc_capnp::exception::Type::Unimplemented);
    capnp::serialize::write_message_to_words(&message)
}

fn build_finish_message(question_id: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut finish = root.init_finish();
    finish.set_question_id(question_id);
    finish.set_release_result_caps(false);
    capnp::serialize::write_message_to_words(&message)
}

fn decode_register_parameters(payload: rpc_capnp::payload::Reader<'_>) -> Option<DecodedRegister> {
    let parameters = payload
        .get_content()
        .get_as::<tunnelrpc_capnp::registration_server::register_connection_params::Reader<'_>>()
        .ok()?;
    let authentication = parameters.reborrow().get_auth().ok()?;
    let options = parameters.reborrow().get_options().ok()?;
    let client = options.reborrow().get_client().ok()?;
    let mut features = Vec::new();
    if let Ok(list) = client.reborrow().get_features() {
        for feature in list.iter().flatten() {
            features.push(feature.to_str().unwrap().to_string());
        }
    }
    Some(DecodedRegister {
        account_tag: authentication
            .get_account_tag()
            .ok()?
            .to_str()
            .ok()?
            .to_string(),
        tunnel_secret: authentication.get_tunnel_secret().ok()?.to_vec(),
        tunnel_identifier: parameters.get_tunnel_id().ok()?.to_vec(),
        connection_index: parameters.get_conn_index(),
        options: ConnectionOptions {
            client: ClientInformation {
                client_identifier: client.get_client_id().ok()?.to_vec(),
                features,
                version: client.get_version().ok()?.to_str().ok()?.to_string(),
                architecture: client.get_arch().ok()?.to_str().ok()?.to_string(),
            },
            origin_local_ip: options.get_origin_local_ip().ok()?.to_vec(),
            replace_existing: options.get_replace_existing(),
            compression_quality: options.get_compression_quality(),
            number_previous_attempts: options.get_num_previous_attempts(),
        },
    })
}

pub async fn serve_mock<S: libcfd_rpc::AsyncStream + Unpin>(
    mut stream: S,
    script: MockScript,
) -> MockObservation {
    let mut observation = MockObservation::default();
    loop {
        let reader = match libcfd_rpc::io::read_message(&mut stream).await {
            Ok(reader) => reader,
            Err(libcfd_rpc::RpcError::Eof) => break,
            Err(error) => panic!("mock server read error: {error}"),
        };

        let (reply, should_close) = {
            let root = reader.get_root::<rpc_capnp::message::Reader>().unwrap();
            match root.reborrow().which().unwrap() {
                rpc_capnp::message::Bootstrap(bootstrap) => {
                    let question_id = bootstrap.unwrap().get_question_id();
                    observation.received.push(Received::Bootstrap);
                    let reply = match &script.bootstrap {
                        BootstrapReply::Capability => build_bootstrap_return(question_id),
                        BootstrapReply::Exception(reason) => {
                            build_exception_return(question_id, reason)
                        }
                    };
                    (Some(reply), false)
                }
                rpc_capnp::message::Call(call) => {
                    let call = call.unwrap();
                    let question_id = call.get_question_id();
                    let interface_id = call.get_interface_id();
                    let method_id = call.get_method_id();
                    observation.received.push(Received::Call {
                        interface_id,
                        method_id,
                    });
                    match &script.call {
                        CallReply::Standard => {
                            let reply = match method_id {
                                0 => {
                                    let payload = call.reborrow().get_params().unwrap();
                                    observation.register = decode_register_parameters(payload);
                                    build_register_return(question_id)
                                }
                                1 | 2 => build_empty_return(question_id),
                                method => panic!("mock server: unexpected method {method}"),
                            };
                            (Some(reply), false)
                        }
                        CallReply::RegisterError {
                            cause,
                            retry_after,
                            should_retry,
                        } => (
                            Some(build_register_error_return(
                                question_id,
                                cause,
                                *retry_after,
                                *should_retry,
                            )),
                            false,
                        ),
                        CallReply::Exception(reason) => {
                            (Some(build_exception_return(question_id, reason)), false)
                        }
                        CallReply::WrongAnswerId => (
                            Some(build_register_return(question_id.wrapping_add(1))),
                            false,
                        ),
                        CallReply::UnexpectedKind => {
                            (Some(build_finish_message(question_id)), false)
                        }
                        CallReply::RawAndClose(bytes) => (Some(bytes.clone()), true),
                        CallReply::Close => (None, true),
                    }
                }
                rpc_capnp::message::Finish(finish) => {
                    observation.received.push(Received::Finish {
                        question_id: finish.unwrap().get_question_id(),
                    });
                    (None, false)
                }
                rpc_capnp::message::Release(_) => {
                    observation.received.push(Received::Release);
                    (None, script.stop_on_release)
                }
                _ => panic!("mock server: unexpected message"),
            }
        };

        if let Some(bytes) = reply {
            libcfd_rpc::io::write_raw(&mut stream, &bytes)
                .await
                .unwrap();
        }
        if should_close {
            break;
        }
    }
    observation
}
