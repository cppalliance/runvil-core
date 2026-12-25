//! The `/v1/infer` contract shared by the client and the Gateway.
//!
//! Decode the request, authorize its public selector and retarget it with
//! [`InferenceRequest::with_model`]. Send zero or more [`event`] frames
//! followed by exactly one [`response`] or [`error`] frame, then close the
//! response body. Use the public selector as the response model.
//! Only a successful final response can authorize local tool dispatch.

use std::time::{Duration, Instant};

use bytes::Bytes;
use runvil_providers::{SseSplitter, ends_sse_event, sse_data};
use serde::{Deserialize, Serialize};

use crate::{
    ClientTiming, Error, ErrorCode, ErrorFact, EventSink, InferenceEvent, InferenceRequest,
    InferenceResponse, ModelId, RawExchange, with_fact,
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "version")]
enum Versioned<T> {
    #[serde(rename = "1")]
    V1(T),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Frame<E, R> {
    Event {
        event: E,
    },
    Response {
        response: R,
    },
    Error {
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        finish_reason: Option<String>,
    },
}

/// Encode a Gateway request without exposing local endpoint identifiers.
///
/// # Errors
/// Rejects a direct model ID or a request that cannot be serialized.
pub fn encode_request(request: &InferenceRequest) -> Result<Vec<u8>, Error> {
    if request.model().server() != ModelId::GATEWAY {
        return Err(Error::invalid_request("expected a Gateway model selector"));
    }
    serde_json::to_vec(&Versioned::V1(request))
        .map_err(|e| Error::invalid_request("cannot encode inference request").with_cause(&e))
}

/// Decode a bounded HTTP body and check the version, history and tools.
///
/// # Errors
/// Rejects invalid requests and unsupported protocol versions.
pub fn decode_request(body: &[u8]) -> Result<InferenceRequest, Error> {
    let Versioned::V1(request) = serde_json::from_slice(body)
        .map_err(|e| Error::invalid_request("expected a v1 inference request").with_cause(&e))?;
    Ok(request)
}

fn frame(value: Frame<&InferenceEvent, &InferenceResponse>) -> Result<String, Error> {
    let json = serde_json::to_string(&Versioned::V1(value))
        .map_err(|e| Error::malformed("cannot encode inference frame").with_cause(&e))?;
    Ok(format!("data: {json}\n\n"))
}

/// Encode a provisional update as a complete SSE frame.
///
/// # Errors
/// Returns an error if the update cannot be serialized.
pub fn event(event: &InferenceEvent) -> Result<String, Error> {
    frame(Frame::Event { event })
}

/// Encode the authoritative reply. Only usage crosses from local metrics.
///
/// # Errors
/// Returns an error if the reply cannot be serialized.
pub fn response(response: &InferenceResponse) -> Result<String, Error> {
    frame(Frame::Response { response })
}

/// Encode a terminal failure using a stable code. Provider diagnostics and
/// deployment details stay at the Gateway.
///
/// # Errors
/// Returns an error if the frame cannot be serialized.
pub fn error(error: &Error) -> Result<String, Error> {
    let code = if model_failure(error.code) {
        error.code
    } else {
        ErrorCode::ServerError
    };
    frame(Frame::Error {
        code: code.tag().into(),
        finish_reason: error
            .facts
            .get(&ErrorFact::FinishReason)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    })
}

fn model_failure(code: ErrorCode) -> bool {
    (400..500).contains(&code.number()) || code == ErrorCode::InvalidValue
}

fn decode_frame(bytes: &[u8]) -> Result<Option<Frame<InferenceEvent, InferenceResponse>>, Error> {
    std::str::from_utf8(bytes).map_err(|_| Error::malformed("invalid inference stream UTF-8"))?;
    let Some(data) = sse_data(bytes) else {
        return Ok(None);
    };
    let Versioned::V1(frame) = serde_json::from_str(&data)
        .map_err(|_| Error::malformed("expected a valid v1 inference frame"))?;
    Ok(Some(frame))
}

pub(crate) async fn read_stream(
    mut next_chunk: impl AsyncFnMut() -> Result<Option<Bytes>, Error>,
    request: &[u8],
    model: &str,
    limit: u64,
    sink: Option<EventSink>,
    started: Instant,
) -> Result<InferenceResponse, Error> {
    let mut splitter =
        SseSplitter::new().with_max_event_bytes(usize::try_from(limit).unwrap_or(usize::MAX));
    let mut received = 0_u64;
    let mut reply = None;
    let mut first = None;
    let mut last = None;
    let mut count = 0_u32;
    loop {
        let chunk = next_chunk().await?;
        let frames = if let Some(bytes) = &chunk {
            received = received.saturating_add(bytes.len() as u64);
            if received > limit {
                return Err(Error::malformed(format!(
                    "response stream exceeds the {limit}-byte limit"
                )));
            }
            splitter.push(bytes)?
        } else {
            // A bare CR delimiter cannot be distinguished from the first
            // byte of a split CRLF until the body ends.
            let tail = splitter.take();
            if tail.is_empty() {
                break;
            }
            if !ends_sse_event(&tail) {
                return Err(Error::malformed("incomplete inference frame"));
            }
            vec![tail]
        };
        for bytes in frames {
            let Some(frame) = decode_frame(&bytes)? else {
                continue;
            };
            if reply.is_some() {
                return Err(Error::malformed("frame after final inference response"));
            }
            match frame {
                Frame::Event { event } => {
                    if matches!(
                        event,
                        InferenceEvent::BlockDelta { .. } | InferenceEvent::ArgumentDelta { .. }
                    ) {
                        let now = Instant::now();
                        first.get_or_insert(now);
                        last = Some(now);
                        count = count.saturating_add(1);
                    }
                    if let Some(send) = &sink {
                        send(event);
                    }
                }
                Frame::Response { response } => {
                    if response.model() != model {
                        return Err(Error::malformed("Gateway replied for a different model"));
                    }
                    reply = Some(response);
                }
                Frame::Error {
                    code,
                    finish_reason,
                } => {
                    let code = ErrorCode::from_tag(&code)
                        .filter(|code| model_failure(*code) || *code == ErrorCode::ServerError)
                        .ok_or_else(|| Error::malformed("unknown inference failure"))?;
                    let mut error = Error::phrased(code);
                    if let Some(reason) = finish_reason {
                        error = with_fact(error, ErrorFact::FinishReason, reason);
                    }
                    return Err(error);
                }
            }
        }
        if chunk.is_none() {
            break;
        }
    }
    let mut response = reply.ok_or_else(|| Error::malformed("missing final inference response"))?;
    let millis = |duration: Duration| (duration.as_secs_f64() * 1_000_000.0).round() / 1000.0;
    let timing = ClientTiming::new(millis(started.elapsed()))
        .with_ttft_ms(first.map(|at| millis(at.duration_since(started))))
        .with_mean_itl_ms(match (first, last) {
            (Some(start), Some(end)) if count > 1 => {
                Some(millis(end.duration_since(start) / (count - 1)))
            }
            _ => None,
        });
    response.metrics.get_or_insert_default().client = Some(timing);
    let request = serde_json::from_slice(request)
        .map_err(|_| Error::invalid_request("cannot capture inference request"))?;
    let body = serde_json::to_value(&response)
        .map_err(|_| Error::malformed("cannot capture inference response"))?;
    Ok(response.with_raw(RawExchange::new(request, body)))
}
