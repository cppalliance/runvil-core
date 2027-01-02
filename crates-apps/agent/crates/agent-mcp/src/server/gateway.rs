//! Loopback HTTP gateway handlers for `GET /v1/models`, `POST /runvil/v1/infer`,
//! `POST /runvil/v1/probe-tools` and `POST /runvil/v1/search`.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use futures_util::Stream;
use http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use rmcp::transport::common::http_header::{EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE};
use runvil_host::client::{
    GatewayErrorResponse, InferWireEvent, InferWireRequest, SearchRequest, encode_sse_event,
};
use runvil_types::{Error, ErrorCode, ErrorFact, StreamEventSink, with_fact};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{DaemonState, RespBody, valid_bearer};
use crate::probe::{AuthorizedProbe, MAX_REQUEST_BYTES};

const MAX_INFER_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_SEARCH_BODY_BYTES: usize = 1024 * 1024;
const SSE_CHANNEL_CAPACITY: usize = 256;

pub(super) struct ActiveGatewayGuard {
    counter: Arc<AtomicU64>,
    last_request: Arc<Mutex<Instant>>,
}

impl ActiveGatewayGuard {
    pub(super) fn acquire(state: &DaemonState) -> Self {
        state.active_gateway_calls.fetch_add(1, Ordering::AcqRel);
        Self {
            counter: Arc::clone(&state.active_gateway_calls),
            last_request: Arc::clone(&state.last_request),
        }
    }
}

impl Drop for ActiveGatewayGuard {
    fn drop(&mut self) {
        *self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SseStream {
    rx: mpsc::Receiver<Bytes>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Stream for SseStream {
    type Item = Result<Frame<Bytes>, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for SseStream {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct ModelsQuery {
    provider: Option<String>,
    discover: bool,
}

enum BodyReadError {
    TooLarge,
    Read(String),
}

pub(super) async fn handle_models(
    req: Request<Incoming>,
    state: &DaemonState,
) -> Response<RespBody> {
    if !valid_bearer(req.headers(), &state.daemon_token) {
        return unauthorized_response();
    }

    let query = match parse_models_query(req.uri().query()) {
        Ok(query) => query,
        Err(err) => return gateway_error_response(err),
    };

    let _guard = ActiveGatewayGuard::acquire(state);
    match state
        .runtime
        .gateway_models(query.provider.as_deref(), query.discover)
        .await
    {
        Ok(list) => {
            let mut response = json_value_response(StatusCode::OK, &list);
            response.headers_mut().insert(
                "runvil-model-identity",
                HeaderValue::from_static("selector-v1"),
            );
            response
        }
        Err(err) => gateway_error_response(err),
    }
}

pub(super) async fn handle_probe_tools(
    req: Request<Incoming>,
    state: &DaemonState,
) -> Response<RespBody> {
    if req.headers().get_all(AUTHORIZATION).iter().count() != 1
        || !valid_bearer(req.headers(), &state.daemon_token)
    {
        return unauthorized_response();
    }
    if req.uri().query().is_some() {
        return gateway_error_response(Error::invalid_request(
            "put the model and allow_charge in the JSON body only",
        ));
    }
    let bytes = match read_capped_body(req.into_body(), MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => {
            return payload_too_large_response("tool check exceeds 64 KiB");
        }
        Err(BodyReadError::Read(_)) => {
            return gateway_error_response(Error::invalid_request("incomplete tool check body"));
        }
    };
    let Ok(AuthorizedProbe { model, consent }) = serde_json::from_slice(&bytes) else {
        return gateway_error_response(Error::invalid_request(
            "expected one endpoint/model, valid settings and allow_charge: true, each field once",
        ));
    };
    let result = agent_host::gateway_probe_tools(&state.runtime, model, consent).await;
    state.touch();
    match result {
        Ok(report) => json_value_response(StatusCode::OK, &report),
        Err(err) => gateway_error_response(err),
    }
}

pub(super) async fn handle_infer(
    req: Request<Incoming>,
    state: &DaemonState,
) -> Response<RespBody> {
    if !valid_bearer(req.headers(), &state.daemon_token) {
        return unauthorized_response();
    }

    let bytes = match read_capped_body(req.into_body(), MAX_INFER_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => {
            return payload_too_large_response("inference request body exceeded the 16 MiB limit");
        }
        Err(BodyReadError::Read(detail)) => {
            return gateway_error_response(Error::invalid_request(format!(
                "failed to read inference request body: {detail}"
            )));
        }
    };

    let wire: InferWireRequest = match serde_json::from_slice(&bytes) {
        Ok(wire) => wire,
        Err(err) => {
            return gateway_error_response(
                Error::invalid_request("invalid inference request payload").with_cause(&err),
            );
        }
    };

    if !wire.stream {
        let _guard = ActiveGatewayGuard::acquire(state);
        return match state.runtime.gateway_infer(wire.request, None).await {
            Ok(resp) => json_value_response(StatusCode::OK, &resp),
            Err(err) => gateway_error_response(err),
        };
    }

    let guard = ActiveGatewayGuard::acquire(state);
    let (tx, rx) = mpsc::channel::<Bytes>(SSE_CHANNEL_CAPACITY);
    let event_tx = tx.clone();
    let sink: StreamEventSink = Arc::new(move |event| {
        if let Ok(encoded) = encode_sse_event(&InferWireEvent::Event(event)) {
            let _ = event_tx.try_send(Bytes::from(encoded));
        }
    });
    let runtime = state.runtime.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        let terminal = match runtime.gateway_infer(wire.request, Some(sink)).await {
            Ok(resp) => InferWireEvent::Response(Box::new(resp)),
            Err(err) => InferWireEvent::Error(err),
        };
        if let Ok(encoded) = encode_sse_event(&terminal) {
            let _ = tx.send(Bytes::from(encoded)).await;
        }
    });

    let stream = SseStream {
        rx,
        task: Some(task),
    };
    let mut resp = Response::new(StreamBody::new(stream).boxed());
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(EVENT_STREAM_MIME_TYPE),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

pub(super) async fn handle_search(
    req: Request<Incoming>,
    state: &DaemonState,
) -> Response<RespBody> {
    if !valid_bearer(req.headers(), &state.daemon_token) {
        return unauthorized_response();
    }

    let bytes = match read_capped_body(req.into_body(), MAX_SEARCH_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => {
            return payload_too_large_response("search request body exceeded the 1 MiB limit");
        }
        Err(BodyReadError::Read(detail)) => {
            return gateway_error_response(Error::from_text(
                ErrorCode::ToolInvalidArguments,
                format!("web_search: failed to read request body: {detail}"),
            ));
        }
    };

    let search_req: SearchRequest = match serde_json::from_slice(&bytes) {
        Ok(req) => req,
        Err(err) => {
            return gateway_error_response(
                Error::from_text(
                    ErrorCode::ToolInvalidArguments,
                    "web_search: invalid request payload",
                )
                .with_cause(&err),
            );
        }
    };

    let _guard = ActiveGatewayGuard::acquire(state);
    match state.runtime.gateway_search(&search_req).await {
        Ok(results) => json_value_response(StatusCode::OK, &results),
        Err(err) => gateway_error_response(err),
    }
}

fn parse_models_query(raw: Option<&str>) -> Result<ModelsQuery, Error> {
    let mut provider: Option<String> = None;
    let mut discover: Option<bool> = None;

    if let Some(query) = raw {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "provider" => {
                    if provider.is_some() {
                        return Err(Error::invalid_request(
                            "duplicate `provider` query parameter",
                        ));
                    }
                    let trimmed = value.trim();
                    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                        return Err(Error::invalid_request(
                            "query parameter `provider` must be non-blank without control characters",
                        ));
                    }
                    provider = Some(trimmed.to_owned());
                }
                "discover" => {
                    if discover.is_some() {
                        return Err(Error::invalid_request(
                            "duplicate `discover` query parameter",
                        ));
                    }
                    discover = Some(match value.as_ref() {
                        "true" => true,
                        "false" => false,
                        other => {
                            return Err(Error::invalid_request(format!(
                                "query parameter `discover` must be `true` or `false`, got `{other}`"
                            )));
                        }
                    });
                }
                other => {
                    return Err(Error::invalid_request(format!(
                        "unknown query parameter `{other}`"
                    )));
                }
            }
        }
    }

    Ok(ModelsQuery {
        provider,
        discover: discover.unwrap_or(true),
    })
}

async fn read_capped_body(body: Incoming, limit: usize) -> Result<Bytes, BodyReadError> {
    match Limited::new(body, limit).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(err) => {
            if err.is::<http_body_util::LengthLimitError>() {
                Err(BodyReadError::TooLarge)
            } else {
                Err(BodyReadError::Read(err.to_string()))
            }
        }
    }
}

fn unauthorized_response() -> Response<RespBody> {
    let err = with_fact(
        Error::new(
            ErrorCode::Unavailable,
            "missing or invalid bearer token",
            "Authentication with the local Runvil daemon failed.",
        ),
        ErrorFact::HttpStatus,
        401,
    );
    json_value_response(StatusCode::UNAUTHORIZED, &GatewayErrorResponse::new(err))
}

fn payload_too_large_response(message: &str) -> Response<RespBody> {
    let err = Error::invalid_request(message);
    json_value_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        &GatewayErrorResponse::new(err),
    )
}

pub(super) fn gateway_error_response(error: Error) -> Response<RespBody> {
    let status = error_http_status(&error);
    json_value_response(status, &GatewayErrorResponse::new(error))
}

fn error_http_status(error: &Error) -> StatusCode {
    if let Some(status) = error.provider_rejection_status() {
        return match status {
            401 => StatusCode::UNAUTHORIZED,
            403 => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_GATEWAY,
        };
    }
    if matches!(
        error.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
        Some("provider_auth" | "brave_auth")
    ) {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    match error.code {
        ErrorCode::InvalidValue
        | ErrorCode::InvalidParts
        | ErrorCode::ContextOverflow
        | ErrorCode::ContextExhausted
        | ErrorCode::Refused
        | ErrorCode::Rejected
        | ErrorCode::ToolInvalidArguments
        | ErrorCode::ArgsInvalid
        | ErrorCode::ModelRequired => StatusCode::BAD_REQUEST,
        ErrorCode::PermissionDenied | ErrorCode::ApprovalRequired => StatusCode::FORBIDDEN,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::RateLimited | ErrorCode::QuotaExhausted => StatusCode::TOO_MANY_REQUESTS,
        ErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        ErrorCode::Overloaded | ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Transport
        | ErrorCode::ServerError
        | ErrorCode::MalformedResponse
        | ErrorCode::EmptyReply
        | ErrorCode::ToolBackend
        | ErrorCode::ToolTransport => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn json_value_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<RespBody> {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Full::new(Bytes::from(bytes)).boxed());
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_MIME_TYPE));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_models_query_accepts_valid_and_rejects_bad_parameters() {
        let default = parse_models_query(None).unwrap();
        assert_eq!(default.provider, None);
        assert!(default.discover);

        let filtered = parse_models_query(Some("provider=openai&discover=false")).unwrap();
        assert_eq!(filtered.provider.as_deref(), Some("openai"));
        assert!(!filtered.discover);

        for bad in [
            "provider=",
            "provider=%20%20",
            "discover=maybe",
            "discover=1",
            "provider=a&provider=b",
            "discover=true&discover=false",
            "unknown=1",
        ] {
            let err = parse_models_query(Some(bad)).err().unwrap();
            assert_eq!(err.code, ErrorCode::InvalidValue, "{bad}");
        }
    }
}
