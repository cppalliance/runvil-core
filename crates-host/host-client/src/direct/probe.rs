//! Checks basic tool calling without executing the tool or retrying the request.

use std::time::{Duration, Instant};

use host_providers::Dialect;
use reqwest::{Client as HttpClient, Response, redirect, retry};
use runvil_context::{InferenceResponse, SharedItem};
use runvil_types::{
    Error, ErrorCode, InferenceOptions, InferenceStopReason, ToolExecutor, ToolOffer,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Client, InferencePhase, Model, provider_rejection_error, read_rejection, read_reply};
use crate::pacer::PacerPermit;
use crate::retry::{MAX_MODEL_RETRY_DELAY, classify_model_http_failure, extract_retry_delay};

/// Records the operator's decision for one potentially billable check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeConsent {
    /// Authorizes one attempt, even if the provider charges for a timeout.
    AllowCharge,
}

/// Reports what the provider demonstrated for the settings tested.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProbeOutcome {
    /// The finished reply requested exactly one client call to `ping` with `{}`.
    Supported,
    /// The provider explicitly rejected tool calling for these settings.
    Unsupported,
    /// The provider timed out or its reply did not establish support.
    Inconclusive,
}

impl Model {
    /// Checks basic tool calling with at most one provider request.
    ///
    /// The provider may charge even on timeout or cancellation. Pass effective
    /// settings and obtain fresh consent before each attempt. This client
    /// neither caches results nor runs the offered tool. A timeout or ambiguous
    /// answer yields [`ToolProbeOutcome::Inconclusive`].
    ///
    /// # Errors
    /// Returns [`Error`] for invalid settings, transport failures or request
    /// rejections such as invalid credentials or rate limits. Correct the cause
    /// or wait for the limit to reset before seeking consent to retry.
    ///
    /// # Examples
    /// ```text
    /// use runvil_host::client::ProbeConsent;
    ///
    /// let outcome = model.probe_tools(&options, ProbeConsent::AllowCharge).await?;
    /// ```
    pub async fn probe_tools(
        &self,
        options: &InferenceOptions,
        consent: ProbeConsent,
    ) -> Result<ToolProbeOutcome, Error> {
        let ProbeConsent::AllowCharge = consent;
        let ping = ToolOffer {
            name: "ping".into(),
            description: "Checks tool calling.".into(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        };
        let request =
            self.prepare_parts(&[SharedItem::user("Call ping once.")], &[ping], options)?;
        // Ordinary inference permits retries. Isolate this billable attempt
        // from that HTTP policy while sharing its quota and response limits.
        let http = HttpClient::builder()
            .tls_backend_rustls()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .build()
            .map_err(|_| Error::specific(ErrorCode::Transport, "cannot initialize HTTP client"))?;
        let client = &self.client;
        let mut permit = client.pacer.acquire(request.est_prompt_tokens).await;
        let started = Instant::now();
        let mut response = match request.post(client, &http).await {
            Ok(response) => response,
            Err(error) if error.code == ErrorCode::Timeout => {
                return Ok(ToolProbeOutcome::Inconclusive);
            }
            Err(error) => return Err(Error::phrased(error.code)),
        };
        drop(request.body_bytes);
        if !response.status().is_success() {
            return rejection(client, response, &mut permit, request.est_prompt_tokens).await;
        }
        permit.note_headers_received(response.headers());
        let timeout = client.receive_timeout;
        let next_chunk = async move || {
            InferencePhase::ReplyBody
                .receive(timeout, response.chunk())
                .await
                .map_err(|_| Error::malformed("incomplete tool check response"))
        };
        match read_reply(
            client,
            request.model_name,
            next_chunk,
            None,
            started,
            &mut permit,
        )
        .await
        {
            Ok(reply) => Ok(outcome(&reply)),
            Err(error) => match error.code {
                ErrorCode::MalformedResponse
                | ErrorCode::EmptyReply
                | ErrorCode::InvalidParts
                | ErrorCode::Refused
                | ErrorCode::Timeout => Ok(ToolProbeOutcome::Inconclusive),
                // Stream error envelopes can echo private request details.
                code => Err(Error::phrased(code)),
            },
        }
    }
}

fn outcome(reply: &InferenceResponse) -> ToolProbeOutcome {
    // Pending calls alone would hide additional provider-executed calls.
    let mut calls = reply.output().iter().flat_map(SharedItem::tool_calls);
    if matches!(
        reply.stop_reason(),
        InferenceStopReason::Stop | InferenceStopReason::ToolCalls
    ) && let Some(call) = calls.next()
        && call.executor == ToolExecutor::Client
        && call.name() == "ping"
        && call.arguments().is_empty()
        && calls.next().is_none()
    {
        ToolProbeOutcome::Supported
    } else {
        ToolProbeOutcome::Inconclusive
    }
}

async fn rejection(
    client: &Client,
    response: Response,
    permit: &mut PacerPermit<'_>,
    est_prompt_tokens: u64,
) -> Result<ToolProbeOutcome, Error> {
    let status = response.status().as_u16();
    if matches!(status, 401 | 403) {
        return Err(provider_rejection_error(status, client.endpoint(), None));
    }
    let headers = response.headers().clone();
    let busy = matches!(status, 429 | 503 | 529);
    if busy && let Some(delay) = extract_retry_delay(&headers, &[]) {
        permit.note_retry_after(delay);
    }
    // The status already established a request failure. An unreadable body
    // cannot establish a capability or erase that failure.
    let body = read_rejection(client, response).await.unwrap_or_default();
    if status == 400
        && matches!(client.dialect(), Dialect::OpenAi | Dialect::OpenAiResponses)
        && let Ok(data) = serde_json::from_slice::<Value>(&body)
        && data["error"]["code"] == "unsupported_parameter"
        && data["error"]["param"] == "tools"
    {
        return Ok(ToolProbeOutcome::Unsupported);
    }
    if busy {
        let delay = extract_retry_delay(&headers, &body)
            .unwrap_or(Duration::from_secs(1))
            .min(MAX_MODEL_RETRY_DELAY);
        permit.release_with_rate_limit(status, delay, &headers, &body, est_prompt_tokens);
    }
    let mut error = classify_model_http_failure(status, &headers, &body, 0);
    error.message.clone_from(&error.prose);
    Err(error)
}

#[cfg(test)]
#[path = "probe-tests.rs"]
mod tests;
