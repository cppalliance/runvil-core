//! Model clients, a Tokio timer and web search resources for a Host.
//!
//! Use [`Broker`] for configured direct models and roles. Build it with
//! [`Broker::builder`] from strings, configured [`Model`] handles, or both,
//! and pass the same `Arc` to ordinary and journaled runs. Both inherit its
//! choices. [`Client`] connects to one endpoint for discovery and model
//! selection; [`Model`] represents one configured model. Both [`Broker`] and
//! [`Model`] implement [`runvil_types::InferenceBroker`]. Pass the configured
//! broker in an `Arc` to [`runvil_harness::RunSetup::new`]. Clone the `Arc` to share
//! the same connection pool and rate limits across runs.
//!
//! ```text
//! use std::sync::Arc;
//! use harness_client::{Broker, TokioTimer};
//! use runvil_harness::RunSetup;
//! use runvil_types::ModelRole;
//!
//! let broker = Broker::builder()
//!     .with_endpoints(endpoints)
//!     .with_model("gemini/gemini-2.5-pro")
//!     .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash")
//!     .build()?;
//! let broker = Arc::new(broker);
//! let timer = Arc::new(TokioTimer);
//! let ordinary = RunSetup::new(recorder, broker.clone(), timer.clone());
//! let recorded = session.setup(broker.clone(), timer);
//! ```
//!
//! `Launch.model` is a display label. The broker selects from the local
//! catalog. Recorded prefixes restore their saved choices.
//!
//! For a single model with a custom context window:
//!
//! ```text
//! use std::num::NonZeroU32;
//! use std::sync::Arc;
//! use harness_client::{Model, TokioTimer};
//! use runvil_harness::harness::MemoryRecorder;
//! use runvil_harness::{Harness, Host, Prompt, RunSetup};
//! use runvil_types::{Error, SecretString};
//!
//! async fn run(host: Arc<Host>, prompt: Arc<Prompt>, key: SecretString) -> Result<String, Error> {
//!     let model = Model::from_slug("anthropic/claude-sonnet-4-5", key)?
//!         .with_context_window(NonZeroU32::new(32_768).unwrap());
//!     let model = Arc::new(model);
//!     let setup = RunSetup::new(Arc::new(MemoryRecorder::new()), model, Arc::new(TokioTimer));
//!     let report = Harness::new(host, prompt, setup).run().await?;
//!     report.result
//! }
//! ```
//!
//! A single [`Model`] lists its configured model. For a multi-model broker,
//! choose an exact ID with [`runvil_harness::RunSetup::selected_model`].
//! An explicit `default` in [`runvil_harness::RunSetup::role_models`] takes precedence.
//!
//! The Harness sends each round through [`runvil_types::InferenceBroker::infer`].
//! [`runvil_harness::RunSetup::streaming`] gives the Host live text
//! and reasoning previews. Only the final reply determines which tools run.
//!
//! [`runvil_harness::Harness::run`] returns recording or history errors directly.
//! Check [`runvil_harness::RunReport::result`] for the final text or the error that
//! ended the run, including model failures and cancellation.
//!
//! ## Web search and timing
//!
//! [`provide_web_search`] offers Brave Search to trusted Plugins through
//! the `runvil/web-search` resource. Each receiving Plugin can read the key.
//!
//! [`TokioTimer`] is the stock timer of a Host that runs on tokio. Each of
//! its sleeps is one sleep on tokio's timer. It is in this crate because
//! `runvil-harness` excludes tokio, and this crate depends on tokio for the sleeps.
//!
//! ## Invariants
//!
//! - Every `InferenceResponse` and `ToolCall` is built through the validating
//!   constructors in `runvil-types`, so the model-independent reply
//!   checks run on every decoded turn.
//! - Credentials stay inside [`runvil_types::SecretString`] and [`WebSearchResource`];
//!   [`provide_web_search`] serializes the
//!   `runvil/web-search` entry for Plugins through [`WebSearchResource`]
//!   without calling `expose_secret` in this crate.

#[cfg(test)]
mod test_support;

use std::time::Duration;

pub use runvil_client::{
    ALL_PROVIDERS, BaseUrl, Broker, BrokerConfig, BrokerPool, Client, DEFAULT_BRAVE_BASE_URL,
    Dialect, Endpoint, InferCall, InferInput, Model, ModelChoice, ProviderSpec, RateLimit,
    SafeSearch, SearchFreshness, SearchRequest, SearchResult, SearchResults, WEB_SEARCH_RESOURCE,
    WebSearchClient, WebSearchResource, provider_by_name, resolve_model_slug,
};
use runvil_harness::harness::{HostResources, Timer};
use runvil_types::{BoxFuture, Error};
use serde_json::Value;

/// The name of the web search resource among a Host's resources. A Plugin
/// may not depend on a Harness crate, so the Plugin that reads the entry
/// writes this same name on its side.
const WEB_SEARCH: &str = WEB_SEARCH_RESOURCE;

/// Offers Brave Search to trusted Plugins. Each Plugin that receives
/// the `runvil/web-search` resource can read the subscription key.
///
/// `current` is asked as each tool call of a Plugin starts. It returns the
/// [`WebSearchResource`] to use right now, or `None` when none is available,
/// which leaves `runvil/web-search` out of that call. The Harness asks on the
/// task that polls the run, so `current` returns at once.
///
/// # Errors
/// Returns the [`InvalidValue`](runvil_types::ErrorCode::InvalidValue) error of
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
