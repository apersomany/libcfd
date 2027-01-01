use crate::error::{Result, RpcError};
use crate::io::{AsyncStream, read_message};
use crate::rpc_capnp;

/// Minimal Cap'n Proto RPC client for tunnel registration.
///
/// Implements the wire sequence cloudflared uses on its control stream:
/// bootstrap to obtain the peer's main interface, then
/// `call`/`return`/`finish` for each registration method. Question ids are
/// allocated monotonically from 0 and the bootstrapped capability is
/// tracked as import id 0.
///
/// Cap'n Proto message construction and decoding use synchronous helpers so
/// no non-`Send` state crosses an await. The generic [`call`](Self::call)
/// boundary requires `Send` callbacks and decoded output.
pub struct RpcClient<S> {
    stream: S,
    next_question: u32,
    has_bootstrap: bool,
}

enum BootstrapOutcome {
    Capability,
    Exception(String),
    NoCapability,
    UnexpectedKind,
}

enum CallOutcome<T> {
    Value(T),
    Exception(String),
    UnexpectedKind,
}

impl<S: AsyncStream + Unpin> RpcClient<S> {
    /// Wraps a bidirectional stream as an RPC client.
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            next_question: 0,
            has_bootstrap: false,
        }
    }

    /// Returns the underlying stream (the connection stays open).
    pub fn into_inner(self) -> S {
        self.stream
    }

    /// Sends `Message::bootstrap` and waits for the return carrying the
    /// peer's main interface. Returns the import id to use for calls.
    pub async fn bootstrap(&mut self) -> Result<u32> {
        if self.has_bootstrap {
            return Err(RpcError::Protocol("bootstrap called twice".into()));
        }
        let question = self.next_question;
        self.next_question += 1;

        tracing::trace!(question, "sending bootstrap");
        let bytes = build_bootstrap(question);
        crate::io::write_raw(&mut self.stream, &bytes).await?;
        let reader = self.read_answer(question).await?;
        let outcome = decode_bootstrap(&reader, question)?;
        drop(reader);
        match outcome {
            BootstrapOutcome::Capability => {
                self.has_bootstrap = true;
                self.send_finish(question, false).await;
                Ok(0)
            }
            BootstrapOutcome::Exception(reason) => {
                self.send_finish(question, true).await;
                Err(RpcError::RemoteCall(reason))
            }
            BootstrapOutcome::NoCapability => {
                self.send_finish(question, true).await;
                Err(RpcError::Protocol(
                    "bootstrap return carried no capability".into(),
                ))
            }
            BootstrapOutcome::UnexpectedKind => {
                self.send_finish(question, true).await;
                Err(RpcError::Protocol(
                    "bootstrap got unexpected return kind".into(),
                ))
            }
        }
    }

    /// Performs a method call on an imported capability, decodes the results
    /// payload with `decode`, then sends `finish` for the question.
    ///
    /// Both callbacks and `T` must be `Send`, so the returned future can be
    /// moved between threads. Cap'n Proto builders/readers stay local to the
    /// synchronous callbacks and must not escape into decoded output.
    ///
    /// Non-`Send` fill captures are rejected.
    ///
    /// ```compile_fail,E0277
    /// use libcfd_rpc::{AsyncStream, RpcClient};
    /// fn non_send_call<S: AsyncStream>(client: &mut RpcClient<S>) {
    ///     let local = std::rc::Rc::new(1);
    ///     let _future = client.call(0, 0, 0,
    ///         move |_| { drop(local); Ok(()) },
    ///         |_| Ok(()));
    /// }
    /// ```
    ///
    /// Non-`Send` decode captures are rejected.
    ///
    /// ```compile_fail,E0277
    /// use libcfd_rpc::{AsyncStream, RpcClient};
    /// fn non_send_call<S: AsyncStream>(client: &mut RpcClient<S>) {
    ///     let local = std::rc::Rc::new(1);
    ///     let _future = client.call(0, 0, 0,
    ///         |_| Ok(()),
    ///         move |_| { drop(local); Ok(()) });
    /// }
    /// ```
    ///
    /// Non-`Send` decoded output is rejected.
    ///
    /// ```compile_fail,E0277
    /// use libcfd_rpc::{AsyncStream, RpcClient};
    /// fn non_send_call<S: AsyncStream>(client: &mut RpcClient<S>) {
    ///     let _future = client.call(0, 0, 0,
    ///         |_| Ok(()),
    ///         |_| Ok(std::rc::Rc::new(1)));
    /// }
    /// ```
    pub async fn call<T: Send>(
        &mut self,
        import_identifier: u32,
        interface_identifier: u64,
        method_identifier: u16,
        fill_parameters: impl FnOnce(&mut rpc_capnp::payload::Builder<'_>) -> Result<()> + Send,
        decode: impl FnOnce(rpc_capnp::payload::Reader<'_>) -> Result<T> + Send,
    ) -> Result<T> {
        if !self.has_bootstrap {
            return Err(RpcError::Protocol("call before bootstrap".into()));
        }
        let question = self.next_question;
        self.next_question += 1;

        tracing::trace!(
            question,
            interface_identifier,
            method_identifier,
            "sending call"
        );
        let bytes = build_call(
            question,
            import_identifier,
            interface_identifier,
            method_identifier,
            fill_parameters,
        )?;
        crate::io::write_raw(&mut self.stream, &bytes).await?;
        let reader = self.read_answer(question).await?;
        let outcome = decode_call(&reader, question, decode)?;
        drop(reader);
        match outcome {
            CallOutcome::Value(value) => {
                self.send_finish(question, false).await;
                Ok(value)
            }
            CallOutcome::Exception(reason) => {
                self.send_finish(question, true).await;
                Err(RpcError::RemoteCall(reason))
            }
            CallOutcome::UnexpectedKind => {
                self.send_finish(question, true).await;
                Err(RpcError::Protocol("call got unexpected return kind".into()))
            }
        }
    }

    /// Reads the peer's next message that matters to `question`.
    ///
    /// Skips late answers to earlier calls, whose futures were dropped, and
    /// the `resolve` that follows a promised bootstrap capability, which can
    /// be called all the same.
    async fn read_answer(
        &mut self,
        question: u32,
    ) -> Result<capnp::message::Reader<capnp::serialize::OwnedSegments>> {
        loop {
            let reader = read_message(&mut self.stream).await?;
            let root = reader.get_root::<rpc_capnp::message::Reader>()?;
            let skip = match root.which()? {
                rpc_capnp::message::Return(answer) => answer?.get_answer_id() < question,
                rpc_capnp::message::Resolve(_) => true,
                _ => false,
            };
            if !skip {
                return Ok(reader);
            }
            tracing::debug!(question, "skipping a message for an earlier question");
        }
    }

    /// Sends `Message::finish` for a resolved or failed question.
    ///
    /// Matches capnp-go by setting `releaseResultCaps` when the return was an exception.
    /// A peer that closes the stream right after its answer does not make the
    /// answer invalid, so a failure is only logged.
    async fn send_finish(&mut self, question: u32, release_result_capabilities: bool) {
        let bytes = build_finish(question, release_result_capabilities);
        if let Err(error) = crate::io::write_raw(&mut self.stream, &bytes).await {
            tracing::debug!(question, "unable to finish a question: {error}");
        }
    }

    /// Releases the bootstrapped capability and returns the underlying
    /// stream. Sends `Message::release` for import id 0, mirroring what
    /// capnp-go sends when a registration client is closed.
    pub async fn close(mut self) -> Result<S> {
        if self.has_bootstrap {
            let bytes = build_release(0, 1);
            crate::io::write_raw(&mut self.stream, &bytes).await?;
            self.has_bootstrap = false;
        }
        Ok(self.stream)
    }
}

fn decode_bootstrap(
    reader: &capnp::message::Reader<capnp::serialize::OwnedSegments>,
    question: u32,
) -> Result<BootstrapOutcome> {
    let root = reader.get_root::<rpc_capnp::message::Reader>()?;
    let answer = expect_return(&root, question)?;
    let payload = match answer.reborrow().which()? {
        rpc_capnp::return_::Results(results) => results?,
        rpc_capnp::return_::Exception(exception) => {
            return Ok(BootstrapOutcome::Exception(
                exception?.get_reason()?.to_str()?.to_string(),
            ));
        }
        _ => return Ok(BootstrapOutcome::UnexpectedKind),
    };
    let capability_table = payload.get_cap_table()?;
    if capability_table.is_empty() {
        return Ok(BootstrapOutcome::NoCapability);
    }
    let descriptor = capability_table.get(0);
    match descriptor.reborrow().which()? {
        rpc_capnp::cap_descriptor::SenderHosted(_)
        | rpc_capnp::cap_descriptor::SenderPromise(_) => Ok(BootstrapOutcome::Capability),
        _ => Ok(BootstrapOutcome::UnexpectedKind),
    }
}

fn decode_call<T>(
    reader: &capnp::message::Reader<capnp::serialize::OwnedSegments>,
    question: u32,
    decode: impl FnOnce(rpc_capnp::payload::Reader<'_>) -> Result<T>,
) -> Result<CallOutcome<T>> {
    let root = reader.get_root::<rpc_capnp::message::Reader>()?;
    let answer = expect_return(&root, question)?;
    match answer.reborrow().which()? {
        rpc_capnp::return_::Results(results) => Ok(CallOutcome::Value(decode(results?)?)),
        rpc_capnp::return_::Exception(exception) => Ok(CallOutcome::Exception(
            exception?.get_reason()?.to_str()?.to_string(),
        )),
        _ => Ok(CallOutcome::UnexpectedKind),
    }
}

fn expect_return<'a>(
    root: &'a rpc_capnp::message::Reader<'a>,
    question: u32,
) -> Result<rpc_capnp::return_::Reader<'a>> {
    match root.reborrow().which()? {
        rpc_capnp::message::Return(return_message) => {
            let return_message = return_message?;
            if return_message.reborrow().get_answer_id() != question {
                return Err(RpcError::Protocol(format!(
                    "answer id {} does not match question {}",
                    return_message.reborrow().get_answer_id(),
                    question
                )));
            }
            Ok(return_message)
        }
        rpc_capnp::message::Abort(exception) => {
            let exception = exception?;
            let reason = exception.get_reason()?.to_str()?.to_string();
            let error_type = exception.get_type()? as u16;
            Err(RpcError::Abort { reason, error_type })
        }
        _ => Err(RpcError::Protocol("expected return message".into())),
    }
}

fn build_bootstrap(question: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut bootstrap = root.init_bootstrap();
    bootstrap.set_question_id(question);
    crate::io::serialize_message(&message)
}

fn build_call<F>(
    question: u32,
    import_identifier: u32,
    interface_identifier: u64,
    method_identifier: u16,
    fill_parameters: F,
) -> Result<Vec<u8>>
where
    F: FnOnce(&mut rpc_capnp::payload::Builder<'_>) -> Result<()>,
{
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut call = root.init_call();
    call.set_question_id(question);
    let mut target = call.reborrow().init_target();
    target.set_imported_cap(import_identifier);
    call.reborrow().set_interface_id(interface_identifier);
    call.reborrow().set_method_id(method_identifier);
    call.reborrow().init_send_results_to().set_caller(());
    let mut payload = call.reborrow().init_params();
    fill_parameters(&mut payload)?;
    Ok(crate::io::serialize_message(&message))
}

fn build_finish(question: u32, release_result_capabilities: bool) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut finish = root.init_finish();
    finish.set_question_id(question);
    finish.set_release_result_caps(release_result_capabilities);
    crate::io::serialize_message(&message)
}

fn build_release(identifier: u32, reference_count: u32) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut release = root.init_release();
    release.set_id(identifier);
    release.set_reference_count(reference_count);
    crate::io::serialize_message(&message)
}

/// Replies to a call with an `unimplemented` exception, mirroring what
/// capnp-go sends when a server does not implement a method.
pub async fn send_exception<S: AsyncStream + Unpin>(
    stream: &mut S,
    question_identifier: u32,
    reason: &str,
) -> Result<()> {
    let bytes = build_exception(question_identifier, reason);
    crate::io::write_raw(stream, &bytes).await
}

/// Builds the framed bytes for an `unimplemented` exception return,
/// mirroring what capnp-go sends when a server does not implement a method.
pub(crate) fn build_exception(question_identifier: u32, reason: &str) -> Vec<u8> {
    let mut message = capnp::message::Builder::new_default();
    let root = message.init_root::<rpc_capnp::message::Builder>();
    let mut return_message = root.init_return();
    return_message.set_answer_id(question_identifier);
    let mut exception = return_message.init_exception();
    exception.set_reason(reason);
    exception.set_type(rpc_capnp::exception::Type::Unimplemented);
    crate::io::serialize_message(&message)
}

/// Summary of an incoming RPC message for server-side dispatch.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// Bootstrap request for the peer's main interface.
    Bootstrap {
        /// Question id to answer.
        question_identifier: u32,
    },
    /// Method call.
    Call {
        /// Question id to answer.
        question_identifier: u32,
        /// Target interface id.
        interface_identifier: u64,
        /// Target method ordinal.
        method_identifier: u16,
    },
    /// Finish for a resolved question.
    Finish {
        /// Question id being released.
        question_identifier: u32,
    },
    /// Capability release.
    Release,
    /// Any Cap'n Proto RPC message kind other than bootstrap, call, finish, or release.
    Other,
}

/// Reads and classifies the next RPC message on a stream without exposing
/// Cap'n Proto types. Returns `None` when the stream ends.
pub async fn read_incoming<S: AsyncStream + Unpin>(stream: &mut S) -> Result<Option<Incoming>> {
    let reader = match read_message(stream).await {
        Ok(reader) => reader,
        Err(RpcError::Eof) => return Ok(None),
        Err(error) => return Err(error),
    };
    let root = reader.get_root::<rpc_capnp::message::Reader>()?;
    match root.reborrow().which()? {
        rpc_capnp::message::Bootstrap(bootstrap) => Ok(Some(Incoming::Bootstrap {
            question_identifier: bootstrap?.get_question_id(),
        })),
        rpc_capnp::message::Call(call) => {
            let call = call?;
            Ok(Some(Incoming::Call {
                question_identifier: call.reborrow().get_question_id(),
                interface_identifier: call.reborrow().get_interface_id(),
                method_identifier: call.reborrow().get_method_id(),
            }))
        }
        rpc_capnp::message::Finish(finish) => Ok(Some(Incoming::Finish {
            question_identifier: finish?.get_question_id(),
        })),
        rpc_capnp::message::Release(_) => Ok(Some(Incoming::Release)),
        _ => Ok(Some(Incoming::Other)),
    }
}
