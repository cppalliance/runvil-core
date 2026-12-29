//! The crate's Plugin, [`Web`], and the Pack it inserts. [`Web`] is the
//! instance the Host holds while the Plugin is loaded: it owns the fetch
//! client, the search client, and the runtime that every request runs on.
//! [`WebPack`] is one run's instance of the Pack `runvil/web`: it lists
//! the Pack's three tools and performs their calls.
//!
//! Both clients are built once, when the Plugin loads. The fetch policy
//! is fixed. A nonempty startup object determines search availability
//! and settings until unload. An empty object lets each call supply its
//! own search resource.

use std::error::Error;

use crate::host_client::WebSearchClient;
use runvil_plugin_sdk::{
    BoxFuture, Caller, Pack, PackInfo, Plugin, Refusal, ToolCall, ToolError, ToolErrorKind,
    ToolInfo, ToolOutput,
};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::config::FetchConfig;
use crate::fetch::{FetchClient, WebFetch};
use crate::search::WebSearch;

/// The Pack's name. Its Pack id is `web`, so a prompt reaches its tools as
/// `web/fetch` and `web/search`.
const PACK_NAME: &str = "runvil/web";

/// The Pack's name and description. Its name is `runvil/web`, so its Pack
/// id is `web`, and a prompt reaches its tools as `web/fetch` and
/// `web/search`.
const INFO: PackInfo = PackInfo::new(PACK_NAME)
    .description(include_str!(concat!(env!("OUT_DIR"), "/index.summary")))
    .lua_prelude(include_str!("web.lua"))
    .help(include_str!(concat!(env!("OUT_DIR"), "/index.md")));

/// The fetch tool's name within the Pack, the last segment of its Lua id.
const FETCH: &str = "fetch";

/// The binary download tool writes to the run's file system.
const DOWNLOAD: &str = "download";

/// The search tool's name within the Pack, the last segment of its Lua id.
const SEARCH: &str = "search";

/// The Plugin instance the Host holds while the Plugin is loaded. It
/// holds what every run shares: the two clients and the runtime that runs
/// every request. Nothing outlives the instance.
impl std::fmt::Debug for Web {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Web").finish_non_exhaustive()
    }
}

/// Shared clients and load-time search settings.
pub struct Web {
    /// `None` selects per-call resources. `Some("{}")` means the startup
    /// settings omitted search, so every Pack must keep it unavailable.
    startup: Option<std::sync::Arc<str>>,
    /// The hardened client every fetch goes through, built once, so every
    /// run shares one connection pool.
    fetch: WebFetch,
    /// Built once so all runs share the client's connection pools and
    /// one limiter per Brave key.
    search: WebSearch,
    /// Runs every request, fetch and search alike: a call spawns its
    /// work here and awaits the task. Two worker threads, with I/O and
    /// time on. Dropping the instance drops it, which joins its threads,
    /// so an unload leaves no thread behind.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "owns the runtime until the Plugin unloads")
    )]
    requests: Requests,
}

// The Host owns the only shutdown handle. Tasks on this private runtime
// receive client data and never retain Web or Requests. Unload can therefore
// join the owner even when called from another runtime's worker.
struct Requests {
    handle: Handle,
    stop: std::sync::mpsc::Sender<()>,
    owner: Option<std::thread::JoinHandle<()>>,
}

impl Requests {
    fn start() -> Result<Self, Refusal> {
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let (stop, stopped) = std::sync::mpsc::channel();
        let owner = std::thread::Builder::new()
            .name("plugin-web-owner".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("plugin-web-requests")
                    .enable_io()
                    .enable_time()
                    .build()
                else {
                    return;
                };
                if ready.send(runtime.handle().clone()).is_ok() {
                    let _ = stopped.recv();
                }
            })
            .map_err(|_| Refusal::new("web could not start the runtime owner"))?;
        let Ok(handle) = started.recv() else {
            let _ = owner.join();
            return Err(Refusal::new("web could not start request workers"));
        };
        Ok(Self {
            handle,
            stop,
            owner: Some(owner),
        })
    }
}

impl Drop for Requests {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
    }
}

impl Web {
    /// The instance whose fetch tool enforces `policy`. [`Plugin::load`]
    /// passes the default policy, and only the crate's tests pass
    /// another.
    ///
    /// # Errors
    /// Returns a [`Refusal`] when the fetch client or the search client
    /// cannot be built, which happens when the TLS backend fails to
    /// start, and when the system will not start a thread of the runtime.
    fn with_fetch_config(policy: FetchConfig) -> Result<Web, Refusal> {
        let fetch = FetchClient::try_with_config(policy).map_err(|error| {
            Refusal::new(format!(
                "web could not build its fetch client: {}",
                chain(&error)
            ))
        })?;
        let search = WebSearchClient::try_new().map_err(|error| {
            Refusal::new(format!(
                "web could not build its search client: {}",
                chain(&error)
            ))
        })?;
        let requests = Requests::start()?;
        Ok(Web {
            startup: None,
            fetch: fetch.tool(requests.handle.clone()),
            search: WebSearch::new(search, requests.handle.clone()),
            requests,
        })
    }
}

impl Plugin for Web {
    /// The name the Plugin reports.
    const NAME: &'static str = "web";
    /// This crate's version.
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PACKS: &'static [PackInfo] = &[INFO];

    /// Builds the fetch client over the default policy and the search
    /// client, and starts the runtime. It refuses the load when one of
    /// the three cannot be built, and it never panics.
    fn load(resources: &str) -> Result<Web, Refusal> {
        let mut input: serde_json::Map<String, serde_json::Value> = serde_json::from_str(resources)
            .map_err(|_| Refusal::new("invalid application settings"))?;
        let mut web = Web::with_fetch_config(FetchConfig::default())?;
        // Check before retaining just the search entry: even unrelated
        // startup settings prevent later calls from supplying a key.
        if !input.is_empty() {
            input.retain(|name, _| name == "runvil/web-search");
            web.startup = Some(serde_json::Value::Object(input).to_string().into());
        }
        Ok(web)
    }

    fn new_pack(&self, _pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        Ok(Box::new(WebPack {
            startup: self.startup.clone(),
            fetch: self.fetch.clone(),
            search: self.search.clone(),
        }))
    }

    fn tools(&self, pack: &str) -> Vec<ToolInfo> {
        if pack == PACK_NAME {
            tools(&self.fetch, &self.search)
        } else {
            Vec::new()
        }
    }

    fn tool_help(&self, pack: &str, tool: &str) -> &str {
        if pack != PACK_NAME {
            return "";
        }
        match tool {
            DOWNLOAD => include_str!(concat!(env!("OUT_DIR"), "/tools/download.md")),
            FETCH => include_str!(concat!(env!("OUT_DIR"), "/tools/fetch.md")),
            SEARCH => include_str!(concat!(env!("OUT_DIR"), "/tools/search.md")),
            _ => "",
        }
    }
}

/// One run's instance of the Pack: its three tools, `fetch`, `search` and `download`.
/// Each tool clones the loaded Plugin's client and runtime handle, so
/// creating a Pack preserves the pacing of searches already in progress.
struct WebPack {
    startup: Option<std::sync::Arc<str>>,
    fetch: WebFetch,
    search: WebSearch,
}

/// The catalog for both Plugin help and execution, under the loaded fetch policy.
fn tools(fetch: &WebFetch, search: &WebSearch) -> Vec<ToolInfo> {
    vec![
        ToolInfo::new(FETCH, fetch.description(), fetch.parameters_schema()),
        ToolInfo::new(SEARCH, search.description(), search.parameters_schema()),
        ToolInfo::new(DOWNLOAD, "Save the complete response body to a file, replacing its contents.", serde_json::json!({
            "type":"object",
            "additionalProperties":false,
            "properties":{
                "url":{"type":"string","description":"Public HTTP or HTTPS URL."},
                "path":{"type":"string","description":"Destination file in the run's file system."}
            },
            "required":["url","path"]
        })).with_changes_files(true),
    ]
}

impl Pack for WebPack {
    fn tools(&self) -> Vec<ToolInfo> {
        tools(&self.fetch, &self.search)
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            // The arguments are parsed once, here, and each tool reads the
            // value.
            let result = match arguments(call.arguments()) {
                Ok(args) => match call.tool() {
                    FETCH if args.get("full").is_some() && call.caller() != Caller::Script => {
                        Err(ToolError::new(
                            ToolErrorKind::InvalidArguments,
                            "web_fetch: full is available only to Lua",
                        ))
                    }
                    FETCH => self.fetch.call(args).await,
                    DOWNLOAD => self.fetch.download(&call, &args).await,
                    SEARCH => {
                        self.search
                            .call(
                                args,
                                self.startup.as_deref().unwrap_or_else(|| call.resources()),
                            )
                            .await
                    }
                    other => Err(ToolError::new(
                        ToolErrorKind::Other,
                        format!("web has no tool named {other}"),
                    )),
                },
                Err(err) => Err(err),
            };
            match (call.caller(), result) {
                (Caller::Model, Err(err)) => Ok(ToolOutput::trusted(err.message().to_owned())),
                (_, result) => result,
            }
        })
    }
}

/// The value of `text`, the JSON text of a call's arguments. The Harness
/// sends the text of a value it holds, so only another Host can send text
/// that is not JSON.
fn arguments(text: &str) -> Result<Value, ToolError> {
    serde_json::from_str(text).map_err(|_| {
        ToolError::new(
            ToolErrorKind::InvalidArguments,
            "web: the call's arguments are not valid JSON",
        )
    })
}

/// The text of `error`, and after it the text of each of its causes that
/// adds something. A client keeps the reason it could not be built, such
/// as a TLS backend that did not start, in the causes of its error.
fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let reason = error.to_string();
        if !text.ends_with(&reason) {
            text.push_str(": ");
            text.push_str(&reason);
        }
        cause = error.source();
    }
    text
}

#[cfg(test)]
#[path = "web-tests.rs"]
mod tests;
