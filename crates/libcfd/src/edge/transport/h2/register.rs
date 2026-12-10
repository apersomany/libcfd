//! The registration RPC on the HTTP/2 control-stream request.

use std::sync::Arc;

use bytes::Bytes;
use h2::RecvStream;
use h2::server::SendResponse;

use super::control;
use crate::error::{Error, Result};

use super::H2Shared;
use super::stream::H2Bidirectional;

/// Runs the registration RPC on the control-stream request, then blocks
/// until shutdown and unregisters.
pub(crate) async fn handle_control_stream(
    request: http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    shared: Arc<H2Shared>,
    registration_tx: tokio::sync::oneshot::Sender<Result<()>>,
) {
    let send = match respond.send_response(http::Response::new(()), false) {
        Ok(send) => send,
        Err(error) => {
            let error = Error::h2(format!("control stream response failed: {error}"));
            let _ = registration_tx.send(Err(error));
            return;
        }
    };
    let body = request.into_body();
    let bidirectional = H2Bidirectional::new(body, send);
    let result = control::register_on_stream(
        bidirectional,
        &shared.tunnel,
        &shared.registration_options,
        &shared.configuration_json,
    )
    .await;
    let client = match result {
        Ok((_details, client)) => client,
        Err(error) => {
            let _ = registration_tx.send(Err(error));
            return;
        }
    };
    shared.registered.fire();
    let _ = registration_tx.send(Ok(()));
    shared.control_shutdown.notified().await;
    let _ = control::unregister(client, shared.grace_period).await;
}
