//! The standard adapter a Host uses to run model rounds and list models
//! through the Runvil Gateway or direct provider endpoints, and to offer web
//! search to the Plugins it loads.
//!
//! [`GatewayBroker`] and [`DirectBroker`] implement
//! [`runvil::harness::InferenceBroker`] for a Host's `RunSetup::new`. This
//! crate re-exports [`GatewayClient`], [`DirectClient`], [`GatewayEndpoint`],
//! [`Endpoint`], [`ProviderSpec`], [`Dialect`], [`BaseUrl`], [`SecretString`],
//! [`WebSearchClient`], [`WebSearchResource`], [`RateLimit`],
//! [`SearchRequest`], [`SearchResult`], and [`SearchResults`] from
//! `runvil-client`.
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
//! - Every `Completion` and `ToolCall` is built through the validating
//!   constructors in `runvil-types`, so the model-independent reply
//!   checks run on every decoded turn.
//! - Credentials stay inside [`SecretString`] and [`WebSearchResource`];
//!   [`provide_web_search`] and [`provide_gateway_resources`] serialize the
//!   `runvil/web-search` entry for Plugins through [`WebSearchResource`]
//!   without calling `expose_secret` in this crate.

#[cfg(test)]
mod test_support;

use std::sync::Arc;
use std::time::Duration;

use runvil::effect::Round;
use runvil::harness::{HostResources, InferenceBroker, PieceSink, Timer};
use runvil::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog};
use runvil::{BoxFuture, Error, ToolInfo};
pub use runvil_client::{
    ALL_PROVIDERS, BaseUrl, DEFAULT_BRAVE_BASE_URL, Dialect, DirectClient, Endpoint, GatewayClient,
    GatewayEndpoint, ProviderSpec, RateLimit, SafeSearch, SearchFreshness, SearchRequest,
    SearchResult, SearchResults, SecretString, WEB_SEARCH_RESOURCE, WebSearchClient,
    WebSearchResource, provider_by_name, resolve_model_slug,
};
use serde_json::Value;

/// The name of the web search resource among a Host's resources. A Plugin
/// may not depend on a Harness crate, so the Plugin that reads the entry
/// writes this same name on its side.
const WEB_SEARCH: &str = WEB_SEARCH_RESOURCE;

/// A model broker that sends the Harness's model rounds directly to a
/// provider (Anthropic, Google Gemini, or any OpenAI-compatible API) through
/// [`DirectClient`].
#[derive(Clone, Debug)]
pub struct DirectBroker(DirectClient);

impl DirectBroker {
    /// Wraps a [`DirectClient`]. Use [`DirectClient::from_endpoint`] to
    /// select a model on a named or keyless endpoint.
    #[must_use]
    pub fn new(client: DirectClient) -> DirectBroker {
        DirectBroker(client)
    }

    /// Creates a broker for a built-in `<provider>/<model>` slug and API key.
    ///
    /// # Errors
    /// Returns an [`Error`] if `slug` does not name a built-in provider and
    /// non-empty upstream model.
    pub fn from_slug(slug: &str, key: SecretString) -> Result<DirectBroker, Error> {
        DirectClient::from_slug(slug, key).map(DirectBroker)
    }
}

impl InferenceBroker for DirectBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        runvil_client::InferenceBroker::models(&self.0)
    }

    fn supports_streaming(&self) -> bool {
        runvil_client::InferenceBroker::supports_streaming(&self.0)
    }

    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        runvil_client::InferenceBroker::chat(
            &self.0, binding, messages, tools, options, round, on_piece,
        )
    }
}

/// A model broker that sends the Harness's model rounds to the Runvil
/// Gateway and lists the Gateway's models through [`GatewayClient`].
#[derive(Clone, Debug)]
pub struct GatewayBroker(GatewayClient);

impl GatewayBroker {
    /// Creates a broker that reaches the Gateway at `endpoint` with the
    /// bearer key `key`.
    #[must_use]
    pub fn new(endpoint: GatewayEndpoint, key: SecretString) -> GatewayBroker {
        GatewayBroker(GatewayClient::new(endpoint, key))
    }
}

impl InferenceBroker for GatewayBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        runvil_client::InferenceBroker::models(&self.0)
    }

    fn supports_streaming(&self) -> bool {
        runvil_client::InferenceBroker::supports_streaming(&self.0)
    }

    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        runvil_client::InferenceBroker::chat(
            &self.0, binding, messages, tools, options, round, on_piece,
        )
    }
}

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
/// [`GatewayBroker::new`] takes, or `None` when there is none right now,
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
///   it, as `GatewayBroker::new` always takes a key; use
///   [`provide_web_search`] for a keyless loopback Gateway or direct Brave
///   Search.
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
    provide_web_search(resources, move || {
        let (endpoint, key) = current()?;
        Some(WebSearchResource::gateway(&endpoint, Some(key)))
    })
}

#[cfg(test)]
fn web_search(current: &impl Fn() -> Option<(GatewayEndpoint, SecretString)>) -> Option<Value> {
    web_search_entry(&|| {
        let (endpoint, key) = current()?;
        Some(WebSearchResource::gateway(&endpoint, Some(key)))
    })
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
