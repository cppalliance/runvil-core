//! Brave HTTP fixtures shared by the search tool and fake Host tests.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::mpsc;
use std::time::Instant;

use crate::host_client::WebSearchClient;
use axum::Router;
use axum::extract::Query;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use runvil_plugin_sdk::{ToolError, ToolOutput};
use serde_json::{Value, json};
use tokio::runtime::Handle;

use crate::search::WebSearch;

/// The path Brave serves below the configured API root.
pub(crate) const ROUTE: &str = "/res/v1/web/search";

/// The subscription token used by [`search`].
pub(crate) const KEY: &str = "tok";

/// A mock server whose task is owned by the test: dropping it aborts the
/// server task deterministically instead of leaking a detached task.
pub(crate) struct MockServer {
    addr: SocketAddr,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    /// Binds an ephemeral port, serves `router`, and returns the address.
    pub(crate) async fn spawn(router: Router) -> MockServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        MockServer { addr, handle }
    }

    /// The Brave API root supplied in the Host's resource entry.
    pub(crate) fn base_url(&self) -> String {
        format!("http://{}/res/v1", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// What reached the mock, independently of when the Host resumed the call.
pub(crate) struct BraveRequest {
    pub(crate) headers: HeaderMap,
    pub(crate) params: HashMap<String, String>,
    pub(crate) arrived: Instant,
}

/// Record the GET before returning the response selected by the query.
pub(crate) fn recording_brave(
    seen: mpsc::Sender<BraveRequest>,
    reply: impl Fn(Option<&str>) -> Response + Clone + Send + Sync + 'static,
) -> Router {
    Router::new().route(
        ROUTE,
        get(
            move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                let reply = reply.clone();
                let seen = seen.clone();
                async move {
                    let query = params.get("q").cloned();
                    let _ = seen.send(BraveRequest {
                        headers,
                        params,
                        arrived: Instant::now(),
                    });
                    reply(query.as_deref())
                }
            },
        ),
    )
}

/// Serialized version 1 resources for the mock endpoint.
pub(crate) fn resources(base_url: &str, api_key: &str, max_rps: f64) -> String {
    json!({
        "runvil/web-search": {
            "version": 1,
            "provider": "brave",
            "api_key": api_key,
            "base_url": base_url,
            "max_rps": max_rps
        }
    })
    .to_string()
}

/// The search tool over `client`, on the test's runtime.
pub(crate) fn tool_over(client: WebSearchClient) -> WebSearch {
    WebSearch::new(client, Handle::current())
}

/// The search tool over the client a Plugin loads with, on the test's
/// runtime.
pub(crate) fn tool() -> WebSearch {
    tool_over(WebSearchClient::try_new().expect("the search client builds"))
}

/// Runs one search with `args` against a mock using [`KEY`].
pub(crate) async fn search(base_url: &str, args: Value) -> Result<ToolOutput, ToolError> {
    tool().call(args, &resources(base_url, KEY, 100.0)).await
}
