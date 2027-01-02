//! Run one model turn through a provider endpoint.
//! Import shared requests, replies and errors from [`runvil_types`].
//!
//! Choose a model with a single `<endpoint>/<model>` string or build a
//! [`Client`] for an [`Endpoint`] to discover deployments first. Call
//! [`Model::infer`] for prompt text or a full conversation with tools.
//! Authorize only [`runvil_context::InferenceResponse::pending_calls`] and use
//! [`runvil_context::InferenceResponse::exchange`] to append the complete model
//! reply and its matching tool replies to history.
//!
//! For a configured set of models, build a [`Broker`] with [`Broker::builder`]
//! using strings, configured [`Model`] handles, or both. Retrieve an exact
//! handle back with [`Broker::model`]. [`BrokerPool`] shares HTTP connections
//! and quota state across clients and brokers. To route turns through a local
//! `runvil serve` daemon or remote Runvil Gateway over `POST /runvil/v1/infer`
//! and `GET /v1/models`, build a [`GatewayBroker`] from [`GatewayConfig`]. Use
//! [`runvil_context::OfflineBroker`] when model access is disabled.
//!
//! ```text
//! use runvil_host::client::{Broker, BrokerPool, Client};
//! use runvil_types::ModelRole;
//!
//! let pool = BrokerPool::default();
//! let client = pool.client(endpoint)?;
//! let choices = client.fetch_models().await?;
//! let selected = client.model_from_info(pick_chat(choices)?)?;
//! let reply = selected.infer("Summarize this change.").await?;
//! let broker = pool.prepare(Broker::builder().with_model(selected), None)?;
//! ```
//!
//! ```text
//! use runvil_host::client::Model;
//! use runvil_host::keys::KeyStore;
//!
//! let endpoints = KeyStore::open_default().endpoints()?;
//! let model = Model::resolve(&endpoints, "openrouter/anthropic/claude-sonnet-4-6")?;
//! let reply = model.infer(&messages).tools(&tools).await?;
//! ```
//!
//! For a local model such as an Unsloth deployment, verify the loaded
//! template's on and off behavior first (see [`Endpoint::validate_model_info`]).
//! Discovery alone never opts a template in.
//!
//! ```text
//! use runvil_types::{InferenceOptions, ThinkingRequest, ThinkingSupport};
//!
//! let mut info = model.model_info().clone();
//! info.thinking = Some(ThinkingSupport::Switchable);
//! info.controls.verified_template_switch = true;
//! let model = model.with_model_info(info)?;
//! let reply = model
//!     .infer("Summarize this.")
//!     .options(InferenceOptions::default().with_thinking(ThinkingRequest::Disabled))
//!     .await?;
//! ```
//!
//! [`runvil_context::SharedItem`] preserves the order of blocks and provider replay data.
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
//! - A [`Client`] sends requests without authentication when the caller
//!   supplies a keyless [`Endpoint`].
//! - Each decoder enforces the response byte cap and its protocol's terminal
//!   signal. Validation rejects partial calls before a tool can run.

mod broker;
mod direct;
mod gateway;
mod pacer;
mod pool;
mod retry;
mod search;
mod sheet;
mod transport;
mod wire;

pub use host_providers::{
    ALL_PROVIDERS, BaseUrl, Dialect, Endpoint, ProviderSpec, provider_by_name, resolve_model_slug,
};

pub use crate::broker::{Broker, BrokerConfig, ModelChoice};
pub use crate::direct::{Client, InferCall, InferInput, Model, ProbeConsent, ToolProbeOutcome};
pub use crate::gateway::{
    GatewayBroker, GatewayConfig, GatewayErrorResponse, InferWireEvent, InferWireRequest,
    ModelsListEntry, ModelsListResponse, ROUTE_INFER, ROUTE_MODELS, decode_sse_event,
    encode_sse_event,
};
pub use crate::pool::BrokerPool;
pub use crate::search::{
    DEFAULT_BRAVE_BASE_URL, ROUTE_SEARCH, RateLimit, SafeSearch, SearchFailure, SearchFreshness,
    SearchRequest, SearchResult, SearchResults, WEB_SEARCH_RESOURCE, WebSearchClient,
    WebSearchResource, canonicalize_web_url, clean_web_url, provide_web_search,
};
pub use crate::sheet::{DEFAULT_MODEL_SHEET_URL, ModelSheetFetch, fetch_model_sheet};
