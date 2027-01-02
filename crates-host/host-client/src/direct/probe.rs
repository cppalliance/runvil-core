//! Checks basic tool calling without executing the tool or retrying the request.

use std::time::{Duration, Instant};

use host_providers::Dialect;
use reqwest::{Client as HttpClient, redirect, retry};
use runvil_context::{InferenceResponse, SharedItem};
use runvil_types::{
    Error, ErrorCode, InferenceOptions, InferenceStopReason, ToolExecutor, ToolOffer,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time;

use super::{InferencePhase, Model, Rejection, read_rejection, read_reply};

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
    /// neither caches results nor runs the offered tool.
    ///
    /// The 120-second deadline includes waiting for quota, sending the request
    /// and reading the reply. Shorter per-receive limits still apply. A timeout
    /// or ambiguous reply yields [`ToolProbeOutcome::Inconclusive`] unless the
    /// provider already rejected the request. Subsequent checks and inference
    /// sharing this rate limiter automatically wait out any remaining cooldown.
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
        let deadline = time::Instant::now() + Duration::from_secs(120);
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
        let Ok(mut permit) =
            time::timeout_at(deadline, client.pacer.acquire(request.est_prompt_tokens)).await
        else {
            return Ok(ToolProbeOutcome::Inconclusive);
        };
        let started = Instant::now();
        // Tokio polls a ready operation even at the deadline. A permit
        // granted then must not authorize a new charge.
        if time::Instant::now() >= deadline {
            return Ok(ToolProbeOutcome::Inconclusive);
        }
        let mut response = match time::timeout_at(deadline, request.post(client, &http)).await {
            Ok(Ok(response)) => response,
            Err(_) => return Ok(ToolProbeOutcome::Inconclusive),
            Ok(Err(error)) if error.code == ErrorCode::Timeout => {
                return Ok(ToolProbeOutcome::Inconclusive);
            }
            Ok(Err(error)) => return Err(Error::phrased(error.code)),
        };
        drop(request.body_bytes);
        if !response.status().is_success() {
            let rejection = Rejection::new(client, &response, permit, None)?;
            // A missing or partial body cannot prove lack of support or
            // erase a failure already established by the status.
            let body = time::timeout_at(deadline, read_rejection(client, response))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            if unsupported(rejection.headers.status, client.dialect(), &body) {
                return Ok(ToolProbeOutcome::Unsupported);
            }
            let (error, _) = rejection.finish(&body, None, client.dialect());
            return Err(error);
        }
        permit.note_headers_received(response.headers());
        let timeout = client.receive_timeout;
        let next_chunk = async move || {
            InferencePhase::ReplyBody
                .receive(timeout, response.chunk())
                .await
                .map_err(|_| Error::malformed("incomplete tool check response"))
        };
        let reply = read_reply(
            client,
            request.model_name,
            next_chunk,
            None,
            started,
            &mut permit,
        );
        match time::timeout_at(deadline, reply).await {
            Err(_) => Ok(ToolProbeOutcome::Inconclusive),
            Ok(Ok(reply)) => Ok(outcome(&reply)),
            Ok(Err(error)) => match error.code {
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

fn unsupported(status: u16, dialect: Dialect, body: &[u8]) -> bool {
    status == 400
        && matches!(dialect, Dialect::OpenAi | Dialect::OpenAiResponses)
        && serde_json::from_slice::<Value>(body).is_ok_and(|data| {
            data["error"]["code"] == "unsupported_parameter" && data["error"]["param"] == "tools"
        })
}

#[cfg(test)]
#[path = "probe-tests.rs"]
mod tests;
