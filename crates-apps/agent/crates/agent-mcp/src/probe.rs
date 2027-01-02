//! Exchanges one explicitly authorized tool check with the loopback gateway.

use std::fmt;
use std::time::Duration;

use agent_host::{ProbeConsent, RoleBindingSpec, ToolProbeReport};
use agent_service::DaemonInfo;
use reqwest::StatusCode;
use runvil_host::client::{BrokerConfig, GatewayErrorResponse};
use runvil_types::{Error, ErrorCode, ModelBindingOptions};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::schema::ROUTE_PROBE_TOOLS;

pub(crate) const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_REPLY_BYTES: usize = 128 * 1024;

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    #[serde(flatten)]
    settings: &'a ModelBindingOptions,
    allow_charge: bool,
}

pub(crate) struct AuthorizedProbe {
    pub(crate) model: RoleBindingSpec,
    pub(crate) consent: ProbeConsent,
}

impl<'de> Deserialize<'de> for AuthorizedProbe {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;

        impl<'de> Visitor<'de> for Fields {
            type Value = AuthorizedProbe;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("one model with allow_charge: true")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                // Reading straight into Value would silently keep the last
                // occurrence of a repeated key, including conflicting consent.
                let mut fields = Map::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if value.is_null() || fields.insert(key, value).is_some() {
                        return Err(de::Error::custom("null or duplicate probe field"));
                    }
                }
                if fields.remove("allow_charge") != Some(Value::Bool(true)) {
                    return Err(de::Error::custom("allow_charge must be true"));
                }
                let model: RoleBindingSpec =
                    serde_json::from_value(Value::Object(fields)).map_err(de::Error::custom)?;
                if BrokerConfig::selector_parts(model.model()).is_none()
                    || model.model().chars().any(char::is_control)
                    || model.model().contains("://")
                {
                    return Err(de::Error::custom("expected endpoint/model"));
                }
                Ok(AuthorizedProbe {
                    model,
                    consent: ProbeConsent::AllowCharge,
                })
            }
        }

        deserializer.deserialize_map(Fields)
    }
}

/// Asks the local daemon to check basic tool calling for one model.
///
/// A new provider request may cost money. Obtain consent for each invocation,
/// even when the daemon might reuse a saved result or an ongoing check.
///
/// # Errors
/// Returns a request, provider or transport error. If the reply was lost,
/// the check may still finish and incur a charge. Correct the cause and ask
/// again before retrying. This call never redirects or resubmits the request.
///
/// # Examples
/// ```text
/// let report = agent_mcp::probe_tools(&daemon, &model, ProbeConsent::AllowCharge).await?;
/// ```
pub async fn probe_tools(
    daemon: &DaemonInfo,
    model: &RoleBindingSpec,
    consent: ProbeConsent,
) -> Result<ToolProbeReport, Error> {
    let ProbeConsent::AllowCharge = consent;
    let body = serde_json::to_vec(&Request {
        model: model.model(),
        settings: model.options(),
        allow_charge: true,
    })
    .map_err(|_| Error::invalid_request("invalid tool check settings"))?;
    if body.len() > MAX_REQUEST_BYTES {
        return Err(Error::invalid_request("tool check exceeds 64 KiB"));
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(150))
        .build()
        .map_err(|_| Error::specific(ErrorCode::Transport, "cannot initialize HTTP client"))?;
    let mut response = client
        .post(format!("{}{ROUTE_PROBE_TOOLS}", daemon.base_url()))
        .bearer_auth(&daemon.token)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|err| transport_error(&err))?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| transport_error(&err))?
    {
        if chunk.len() > MAX_REPLY_BYTES - bytes.len() {
            return Err(Error::malformed("tool check reply exceeds 128 KiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let status = response.status();
    if status == StatusCode::OK {
        return serde_json::from_slice(&bytes)
            .map_err(|_| Error::malformed("invalid tool check reply"));
    }
    if (status.is_client_error() || status.is_server_error())
        && let Ok(envelope) = serde_json::from_slice::<GatewayErrorResponse>(&bytes)
    {
        return Err(envelope.into_error());
    }
    let code = match status {
        StatusCode::TOO_MANY_REQUESTS => ErrorCode::RateLimited,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ErrorCode::PermissionDenied,
        StatusCode::SERVICE_UNAVAILABLE => ErrorCode::Unavailable,
        _ => ErrorCode::Transport,
    };
    Err(Error::specific(
        code,
        format!("daemon returned HTTP {}", status.as_u16()),
    ))
}

fn transport_error(error: &reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::specific(ErrorCode::Timeout, "timed out waiting for the daemon")
    } else {
        Error::specific(
            ErrorCode::Transport,
            "could not exchange a tool check with the daemon",
        )
    }
}
