//! Start the SDK worker without consuming the caller's first response stream.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use http::{HeaderName, HeaderValue};
use rmcp::RoleClient;
use rmcp::model::{
    ClientJsonRpcMessage, ClientRequest, PingRequest, RequestId, ServerJsonRpcMessage, ServerResult,
};
use rmcp::transport::common::client_side_sse::{BoxedSseResponse, NeverRetry};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse,
};
use rmcp::transport::{StreamableHttpClientTransport, Transport};
use runvil_types::SecretString;

use crate::error::McpError;

pub(super) async fn connect(
    url: String,
    bearer_token: Option<&SecretString>,
) -> Result<impl Transport<RoleClient>, McpError> {
    let client = reqwest::Client::builder()
        .tcp_nodelay(true)
        .no_proxy()
        .pool_max_idle_per_host(8)
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut config =
        StreamableHttpClientTransportConfig::with_uri(url).reinit_on_expired_session(false);
    if let Some(token) = bearer_token {
        config = config.auth_header(token.expose_secret());
    }
    config.retry_config = Arc::new(NeverRetry::default());
    let mut transport = StreamableHttpClientTransport::with_client(BridgeClient(client), config);

    // rmcp 3.17 treats the first POST as a handshake even for tools/call.
    // Its expect_initialized discards intervening progress and blocks other
    // sends. Complete that step entirely in process. The worker then handles
    // a real initialize, discovery or direct call through its normal paths.
    let mut ping = PingRequest::default();
    ping.extensions.insert(LocalBootstrap);
    let message =
        ClientJsonRpcMessage::request(ClientRequest::PingRequest(ping), RequestId::Number(0));
    transport.send(message).await.map_err(|err| {
        McpError::Io(io::Error::other(format!(
            "sending MCP bridge bootstrap ping: {err}"
        )))
    })?;
    if !matches!(
        transport.receive().await,
        Some(ServerJsonRpcMessage::Response(_))
    ) {
        return Err(io::Error::other("MCP bridge transport failed to start").into());
    }
    Ok(transport)
}

// Extensions are local to the process. A caller ping, even with ID zero,
// can never be mistaken for the worker's private startup message.
#[derive(Clone)]
struct LocalBootstrap;

#[derive(Clone)]
struct BridgeClient(reqwest::Client);

impl StreamableHttpClient for BridgeClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        if let ClientJsonRpcMessage::Request(request) = &message
            && let ClientRequest::PingRequest(ping) = &request.request
            && ping.extensions.get::<LocalBootstrap>().is_some()
        {
            let reply = ServerJsonRpcMessage::response(ServerResult::empty(()), request.id.clone());
            return Ok(StreamableHttpPostResponse::Json(reply, None));
        }
        self.0
            .post_message(uri, message, session_id, auth_header, headers)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.0
            .delete_session(uri, session_id, auth_header, headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        self.0
            .get_stream(uri, session_id, last_event_id, auth_header, headers)
            .await
    }
}
