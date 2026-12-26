//! Run one model turn through a provider endpoint.
//! Import shared requests, replies and errors from [`runvil_types`].
//! Use [`runvil_types::InferenceRequest::prompt`] for a question or
//! [`runvil_types::InferenceRequest::new`] for a conversation with tools.
//! Send it with [`runvil_types::InferenceBroker::infer`] and read
//! [`runvil_types::InferenceResponse::visible_text`] for the answer.
//! Authorize only [`runvil_types::InferenceResponse::pending_calls`].
//! Use [`runvil_types::InferenceResponse::exchange`] to append the complete
//! model reply and its matching tool replies to history.
//!
//! For a configured set of direct models, build a [`Broker`] from
//! [`BrokerConfig`]. It supplies the selected model and role bindings to
//! ordinary and journaled runs. Its catalog is local. Use [`DirectClient`]
//! for one model or explicit provider discovery and
//! [`runvil_types::OfflineInferenceBroker`] when model access is disabled.
//! All implement [`runvil_types::InferenceBroker`].
//!
//! ```text
//! use runvil_types::ModelRole;
//!
//! let config = BrokerConfig::new(endpoints)
//!     .with_model("gemini/gemini-2.5-pro")
//!     .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
//! let broker = Arc::new(Broker::new(config)?);
//! let setup = RunSetup::new(recorder, broker.clone(), timer);
//! ```
//!
//! [`DirectClient::from_endpoint`] selects a model on a local or cloud
//! [`Endpoint`]. Each endpoint has an ID for routing, a shared [`ProviderSpec`]
//! for its name and [`Dialect`], a [`BaseUrl`] and an optional [`runvil_types::SecretString`].
//! [`BrokerPool`] shares HTTP connections and quota state across direct brokers.
//! Local catalogs start with exact provider profiles. To use live deployment
//! facts, pass the matching [`DirectClient::fetch_models`] entry to
//! [`DirectClient::with_model_info`] or [`BrokerConfig::with_model_info`].
//! A plain request also works on an unknown model. An explicit reasoning
//! selection requires verified support.
//!
//! ```text
//! use runvil_types::{InferenceBroker, InferenceOptions, InferenceRequest, ThinkingEffort};
//!
//! let info = client.model_info();
//! let request = InferenceRequest::prompt(info.id().clone(), "Review this change.")
//!     .with_options(InferenceOptions::default().with_effort(ThinkingEffort::Highest))
//!     .resolve_for(info)?;
//! let reply = client.infer(request, None).await?;
//! ```
//!
//! For a local model such as an Unsloth deployment, verify the loaded
//! template's on and off behavior first (see [`Endpoint::validate_model_info`]).
//! Discovery alone never opts a template in. Install the same snapshot with
//! [`BrokerConfig::with_model_info`] when configuring multiple models.
//!
//! ```text
//! use runvil_types::{InferenceBroker, InferenceOptions, InferenceRequest, ThinkingRequest, ThinkingSupport};
//!
//! let mut info = client.model_info().clone();
//! info.thinking = Some(ThinkingSupport::Switchable);
//! info.controls.verified_template_switch = true;
//! let client = client.with_model_info(info)?;
//! let request = InferenceRequest::prompt(client.model_id().clone(), "Summarize this.")
//!     .with_options(InferenceOptions::default().with_thinking(ThinkingRequest::Disabled));
//! let reply = client.infer(request, None).await?;
//! ```
//!
//! [`runvil_types::Message`] preserves the order of blocks and provider replay data.
//! [`runvil_types::ToolOffer`] and [`runvil_types::InferenceOptions`] describe tools and settings.
//!
//! ## Invariants
//!
//! - Every failure is a [`runvil_types::Error`] with a
//!   [`runvil_types::ErrorCode`]. Its `prose` holds
//!   this crate's own wording and never server text. Server text goes in the
//!   `message` only, bounded and control-escaped.
//! - A credential is never written to logs, `Debug`, `Display`, or error text.
//! - The client uses [`runvil_types::SecretString::expose_secret`] to set each outbound
//!   authentication header (`Authorization`, `x-api-key`, `x-goog-api-key`,
//!   or `x-subscription-token`). [`BrokerPool`] identifies a credential by
//!   its SHA-256 fingerprint and keeps authentication on each request.
//! - A [`DirectClient`] sends requests without authentication when the
//!   caller supplies a keyless [`Endpoint`].
//! - Each decoder enforces the response byte cap and its protocol's terminal
//!   signal. Validation rejects partial calls before a tool can run.

mod broker;
mod direct;
mod pacer;
mod pool;
mod retry;
mod search;
mod transport;
mod wire;

pub use runvil_providers::{
    ALL_PROVIDERS, BaseUrl, Dialect, Endpoint, ProviderSpec, provider_by_name, resolve_model_slug,
};

pub use crate::broker::{Broker, BrokerConfig};
pub use crate::direct::DirectClient;
pub use crate::pool::BrokerPool;
pub use crate::search::{
    DEFAULT_BRAVE_BASE_URL, RateLimit, SafeSearch, SearchFailure, SearchFreshness, SearchRequest,
    SearchResult, SearchResults, WEB_SEARCH_RESOURCE, WebSearchClient, WebSearchResource,
    canonicalize_web_url, clean_web_url,
};
