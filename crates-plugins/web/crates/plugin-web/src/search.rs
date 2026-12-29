//! The `web_search` tool validates arguments and reads `runvil/web-search`
//! from the startup settings or call resources selected by the Pack.
//! It runs [`WebSearchClient`] on the Plugin's runtime and returns trusted
//! compact JSON.
//!
//! The Host polls a call on a thread of its own, which has no context of
//! the Plugin's runtime, and [`WebSearchClient`] needs that context for
//! both its rate-limiter timer and its HTTP exchange. So a call runs the
//! search as a task on the runtime, through [`task::run`], and awaits the
//! task, which wakes the call when it ends.

use crate::host_client::{SearchFailure, SearchRequest, WebSearchClient, WebSearchResource};
use runvil_plugin_sdk::{ToolError, ToolErrorKind, ToolOutput};
use tokio::runtime::Handle;

use crate::task;

/// The largest accepted `query` string, in characters (Brave's documented cap).
const MAX_QUERY_LEN: usize = 400;
/// The inclusive upper bound on the requested result `count`.
const MAX_COUNT: u32 = 20;
/// The inclusive upper bound on requested `max_snippets`.
const MAX_SNIPPETS: u32 = 3;
/// The largest accepted free-form string argument (country, language, domain).
const MAX_STRING_LEN: usize = 128;
/// The largest number of hostnames accepted in a domain include/exclude list.
const MAX_DOMAINS: usize = 20;

/// A tool that calls Brave through [`WebSearchClient`] using the Host's
/// `runvil/web-search` resource entry.
///
/// Clones of the loaded Plugin's [`WebSearchClient`] share connection
/// pools and one limiter per Brave key. The client handles spacing and
/// cooldown for initial attempts and retries on the Plugin's runtime.
#[derive(Debug, Clone)]
pub(crate) struct WebSearch {
    /// The shared client every search goes through.
    client: WebSearchClient,
    /// The Plugin's runtime, which runs each search.
    runtime: Handle,
}

impl WebSearch {
    /// Builds the tool over `client`, spawning every search onto `runtime`.
    pub(crate) fn new(client: WebSearchClient, runtime: Handle) -> WebSearch {
        WebSearch { client, runtime }
    }

    /// The one sentence the model reads to decide when to search.
    #[expect(
        clippy::unused_self,
        reason = "both tools' descriptions and schemas are read through the tool, as the fetch tool's schema reads its policy"
    )]
    pub(crate) fn description(&self) -> &'static str {
        // Keep this sentence aligned with shipped prompts/picker fixtures; knobs
        // live in parameters_schema so capability bind stays stable.
        "Search the web and return a list of results (title, url, description)."
    }

    /// The JSON Schema for a search's arguments.
    #[expect(
        clippy::unused_self,
        reason = "both tools' descriptions and schemas are read through the tool, as the fetch tool's schema reads its policy"
    )]
    pub(crate) fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query.",
                    "minLength": 1,
                    "maxLength": MAX_QUERY_LEN
                },
                "count": {
                    "type": "integer",
                    "description": "Max number of results.",
                    "minimum": 1,
                    "maximum": MAX_COUNT
                },
                "max_snippets": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_SNIPPETS,
                    "description": "Maximum extra snippets per result (0..=3). Pass 0 for lightweight title+description discovery. Omit for rank-tiered defaults."
                },
                "freshness": {
                    "type": "string",
                    "description": "Freshness filter.",
                    "enum": ["pd", "pw", "pm", "py"]
                },
                "country": {
                    "type": "string",
                    "description": "Country code for the search.",
                    "maxLength": MAX_STRING_LEN
                },
                "search_lang": {
                    "type": "string",
                    "description": "Search language code.",
                    "maxLength": MAX_STRING_LEN
                },
                "safesearch": {
                    "type": "string",
                    "description": "SafeSearch level.",
                    "enum": ["off", "moderate", "strict"]
                },
                "include_domains": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": MAX_DOMAINS,
                    "description": "Only keep results from these hostnames."
                },
                "exclude_domains": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": MAX_DOMAINS,
                    "description": "Drop results from these hostnames."
                }
            },
            "required": ["query"]
        })
    }

    /// Validates `args`, reads where the search goes from `resources`,
    /// runs the search on the Plugin's runtime, and returns the results
    /// as trusted compact JSON. Dropping
    /// the returned future aborts the search. While queued, the call can
    /// be cancelled without delaying the next send for that Brave key.
    ///
    /// # Errors
    /// Returns a [`ToolError`] for invalid arguments, for resources whose
    /// `runvil/web-search` entry is missing or invalid, for a
    /// search whose backend or transport fails, and for a search task that
    /// did not finish.
    pub(crate) async fn call(
        &self,
        args: serde_json::Value,
        resources: &str,
    ) -> Result<ToolOutput, ToolError> {
        // Validate arguments before the resource entry is read, so a call
        // with invalid arguments fails the same way under every Host.
        let request = SearchRequest::from_args(args).map_err(tool_error)?;
        let resource = WebSearchResource::from_resources_json(resources).map_err(tool_error)?;

        // The task is all the call awaits, so both the rate-limiter sleep
        // and the HTTP exchange run inside the Plugin's tokio runtime.
        let client = self.client.clone();
        let search = async move {
            client
                .search_filtered(&resource, &request, |hit| !pdf_link(&hit.url))
                .await
        };
        let Some(searched) = task::run(&self.runtime, search).await else {
            return Err(ToolError::new(
                ToolErrorKind::Other,
                "web_search: the search task did not finish",
            ));
        };
        let results = searched.map_err(tool_error)?;
        let body = serde_json::to_string(&results).map_err(|_| {
            ToolError::new(
                ToolErrorKind::Other,
                "web_search: the results could not be rendered",
            )
        })?;

        Ok(ToolOutput::trusted(body))
    }
}

/// Identify PDF links before the client counts results. Avoid probing
/// results over the network or mistaking an article about PDFs for a file.
fn pdf_link(link: &str) -> bool {
    let Ok(url) = url::Url::parse(link) else {
        return false;
    };
    let pdf_path = |path: &str| {
        let path = path.trim_end_matches('/').to_ascii_lowercase();
        path.rsplit_once('.').is_some_and(|(_, ext)| ext == "pdf") || path.ends_with("%2epdf")
    };
    pdf_path(url.path())
        || url
            .query_pairs()
            .any(|(key, value)| match key.to_ascii_lowercase().as_str() {
                "format" | "type" | "output" => {
                    value.eq_ignore_ascii_case("pdf")
                        || value.eq_ignore_ascii_case("application/pdf")
                }
                "file" | "filename" | "download" => pdf_path(&value),
                _ => false,
            })
}

/// Reports the search client's failure category and redacted message to the SDK.
fn tool_error(err: impl Into<SearchFailure>) -> ToolError {
    let (kind, message) = match err.into() {
        SearchFailure::InvalidArguments(message) => (ToolErrorKind::InvalidArguments, message),
        SearchFailure::Transport(message) => (ToolErrorKind::Transport, message),
        SearchFailure::Backend(message) => (ToolErrorKind::Backend, message),
        SearchFailure::Other(message) => (ToolErrorKind::Other, message),
    };
    ToolError::new(kind, message)
}

#[cfg(test)]
#[path = "search-tests.rs"]
mod tests;
