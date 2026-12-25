//! Model clients, a Tokio timer and web search resources for a Host.
//!
//! Use [`Broker`] for configured direct models and roles. Build it once
//! from [`BrokerConfig`] and pass the same `Arc` to ordinary and journaled
//! runs. Both inherit its choices. [`DirectClient`] is for one model or
//! explicit discovery. [`GatewayClient`] uses a Gateway. All implement
//! [`runvil::harness::InferenceBroker`]. Pass the configured client in an
//! `Arc` to [`runvil::RunSetup::new`]. Clone the `Arc` to share the same
//! connection pool and rate limits across runs.
//!
//! ```text
//! use std::sync::Arc;
//! use harness_client::{Broker, BrokerConfig, TokioTimer};
//! use runvil::{RunSetup, model::ModelRole};
//!
//! let config = BrokerConfig::new(endpoints)
//!     .with_model("gemini/gemini-2.5-pro")
//!     .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
//! let broker = Arc::new(Broker::new(config)?);
//! let timer = Arc::new(TokioTimer);
//! let ordinary = RunSetup::new(recorder, broker.clone(), timer.clone());
//! let recorded = session.setup(broker.clone(), timer)?;
//! ```
//!
//! For direct inference leave `Launch.model` unset. The configured catalog
//! is local. Recorded prefixes restore their saved choices.
//!
//! For a single model with a custom context window:
//!
//! ```text
//! use std::num::NonZeroU32;
//! use std::sync::Arc;
//! use harness_client::{DirectClient, SecretString, TokioTimer};
//! use runvil::harness::MemoryRecorder;
//! use runvil::{Error, Harness, Host, Prompt, RunSetup};
//!
//! async fn run(host: Arc<Host>, prompt: Arc<Prompt>, key: SecretString) -> Result<String, Error> {
//!     let client = DirectClient::from_slug("anthropic/claude-sonnet-4-5", key)?
//!         .with_context_window(NonZeroU32::new(32_768).unwrap());
//!     let client = Arc::new(client);
//!     let setup = RunSetup::new(Arc::new(MemoryRecorder::new()), client, Arc::new(TokioTimer));
//!     let report = Harness::new(host, prompt, setup).run().await?;
//!     report.result
//! }
//! ```
//!
//! A direct client lists only its configured model. Gateway discovery
//! (`GET /v1/models`) can list more models than the Harness can use.
//! [`GatewayClient::fetch_models`] keeps sparse entries. The Gateway's
//! [`runvil::harness::InferenceBroker::models`] skips entries without a
//! context window and requires a positive window and a thinking mode for
//! the rest. To choose a Gateway model instead of the first catalog entry, call
//! [`setup.selected_model(ModelId::gateway(name)?)`](runvil::RunSetup::selected_model).
//! An explicit `default` in [`runvil::RunSetup::role_models`] takes precedence.
//!
//! The Harness sends each round through [`runvil::harness::InferenceBroker::infer`].
//! A direct client speaks the provider's protocol. A Gateway client sends a
//! versioned request to `/v1/infer` and expects the public model selector in
//! the final reply. [`runvil::RunSetup::streaming`] gives the Host live text
//! and reasoning previews. Only the final reply determines which tools run.
//!
//! [`runvil::Harness::run`] returns recording or history errors directly.
//! Check [`runvil::RunReport::result`] for the final text or the error that
//! ended the run, including model failures and cancellation.
//!
//! ## Web search and timing
//!
//! [`provide_web_search`] and [`provide_gateway_resources`] offer web search to
//! the Plugins a Host loads through the C contract under the entry
//! `runvil/web-search`, backed by either a Runvil Gateway (keyed or keyless
//! loopback) or direct Brave Search through [`WebSearchResource`].
//!
//! [`TokioTimer`] is the stock timer of a Host that runs on tokio. Each of
//! its sleeps is one sleep on tokio's timer. It is in this crate because
//! `runvil` excludes tokio, and this crate depends on tokio for the sleeps.
//!
//! ## Invariants
//!
//! - Every `InferenceResponse` and `ToolCall` is built through the validating
//!   constructors in `runvil-types`, so the model-independent reply
//!   checks run on every decoded turn.
//! - Credentials stay inside [`SecretString`] and [`WebSearchResource`];
//!   [`provide_web_search`] and [`provide_gateway_resources`] serialize the
//!   `runvil/web-search` entry for Plugins through [`WebSearchResource`]
//!   without calling `expose_secret` in this crate.

#[cfg(test)]
mod test_support;

use std::time::Duration;

use runvil::harness::{HostResources, Timer};
use runvil::{BoxFuture, Error};
pub use runvil_client::{
    ALL_PROVIDERS, BaseUrl, Broker, BrokerConfig, BrokerPool, DEFAULT_BRAVE_BASE_URL, Dialect,
    DirectClient, Endpoint, GatewayClient, GatewayEndpoint, ModelSelection, ProviderSpec,
    RateLimit, SafeSearch, SearchFreshness, SearchRequest, SearchResult, SearchResults,
    SecretString, WEB_SEARCH_RESOURCE, WebSearchClient, WebSearchResource, provider_by_name,
    resolve_model_slug,
};
use serde_json::Value;

/// The name of the web search resource among a Host's resources. A Plugin
/// may not depend on a Harness crate, so the Plugin that reads the entry
/// writes this same name on its side.
const WEB_SEARCH: &str = WEB_SEARCH_RESOURCE;

/// Offers `resources` a `runvil/web-search` entry backed by either a Runvil
/// Gateway (keyed or keyless loopback) or direct Brave Search.
///
/// `current` is asked as each tool call of a Plugin starts. It returns the
/// [`WebSearchResource`] to use right now, or `None` when none is available,
/// which leaves `runvil/web-search` out of that call. The Harness asks on the
/// task that polls the run, so `current` returns at once.
///
/// # Errors
/// Returns the [`InvalidValue`](runvil::ErrorCode::InvalidValue) error of
/// [`HostResources::provide`], with the reason `duplicate_name`, when
/// `resources` offers `runvil/web-search` already. The error names the
/// resource and holds no key, and `resources` stays as it was.
pub fn provide_web_search(
    resources: &mut HostResources,
    current: impl Fn() -> Option<WebSearchResource> + Send + Sync + 'static,
) -> Result<(), Error> {
    resources.provide(WEB_SEARCH, move || web_search_entry(&current))
}

/// Serializes the [`WebSearchResource`] that `current` returns, or `None`
/// when it returns none.
fn web_search_entry(current: &impl Fn() -> Option<WebSearchResource>) -> Option<Value> {
    serde_json::to_value(current()?).ok()
}

/// Offers `resources` everything the Gateway serves to Plugins.
///
/// `current` is asked as each tool call of a Plugin starts. It returns
/// the Gateway to use right now, as the API root and the bearer key that
/// [`GatewayClient::new`] takes, or `None` when there is none right now,
/// which leaves the Gateway's resources out of that call. The Harness asks
/// on the task that polls the run, so `current` returns at once.
///
/// The Gateway serves Plugins one resource, its web search, under the
/// name `runvil/web-search`. The entry is a JSON object:
///
/// ```json
/// {
///   "version": 1,
///   "url": "http://127.0.0.1:52814/v1/tools/web_search",
///   "api_key": "..."
/// }
/// ```
///
/// What the entry tells the Plugin that reads it:
///
/// - `version` 1 means: send the Gateway's web search request as the
///   JSON body of a POST to `url`, and read the Gateway's web search
///   reply. The version is in the entry and never in the request body,
///   because the Gateway refuses a body that holds a field it does not
///   know.
/// - `url` is the Gateway's web search route: the API root, then
///   `/tools/web_search`.
/// - `api_key`, when present, goes in the request as the header
///   `Authorization: Bearer <api_key>`. An entry without it means a
///   request with no `Authorization` header. This function always writes
///   the key supplied by `current`. Use [`provide_web_search`] for a keyless
///   loopback Gateway or direct Brave Search.
///
/// The entry holds the key as plain text, because the Plugin presents it
/// to the Gateway itself. Every Plugin that is lent `resources` can
/// therefore read the key.
///
/// # Errors
/// Returns the [`InvalidValue`](runvil::ErrorCode::InvalidValue) error of
/// [`HostResources::provide`], with the reason `duplicate_name`, when
/// `resources` offers `runvil/web-search` already. The error names the
/// resource and holds no key, and `resources` stays as it was.
pub fn provide_gateway_resources(
    resources: &mut HostResources,
    current: impl Fn() -> Option<(GatewayEndpoint, SecretString)> + Send + Sync + 'static,
) -> Result<(), Error> {
    provide_web_search(resources, gateway_search(current))
}

fn gateway_search(
    current: impl Fn() -> Option<(GatewayEndpoint, SecretString)>,
) -> impl Fn() -> Option<WebSearchResource> {
    move || {
        let (endpoint, key) = current()?;
        Some(WebSearchResource::gateway(&endpoint, Some(key)))
    }
}

/// The timer of a Host that runs on tokio.
///
/// A Host passes `Arc::new(TokioTimer)` to `RunSetup::new`. Each sleep is one
/// `tokio::time::sleep`. When a stop or a cancel ends a wait, the Harness
/// drops the future, and the drop removes the sleep from tokio's timer.
/// `now` is the trait's default, which reads the system clock.
///
/// A sleep needs a tokio runtime with its timer, from the call of `sleep`
/// to the end of the future. A Host that uses this timer must therefore
/// await `Harness::run` inside such a runtime.
#[derive(Debug)]
pub struct TokioTimer;

impl Timer for TokioTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

#[cfg(test)]
#[path = "lib-tests.rs"]
mod tests;

#[cfg(test)]
#[path = "broker-tests-request.rs"]
mod request_tests;
