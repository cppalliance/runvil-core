//! `plugin-web` - the web Plugin. It inserts one Pack, `runvil/web`,
//! which lets a run search the web, read pages and download files.
//!
//! The Pack's id is `web`, and it has three tools:
//!
//! | Lua id | Name the model calls | What a call does |
//! |---|---|---|
//! | `web/fetch` | `web_fetch` | Fetches one page and answers its main content as markdown. |
//! | `web/download` | `web_download` | Saves response bytes through the Host. |
//! | `web/search` | `web_search` | Runs one web search and answers a list of results. |
//!
//! A script calls a tool by its Lua id, `tools.call("web/fetch", { url
//! = "https://example.com/" })`, and offers it to the model with
//! `tools.offer("web/fetch")`. No tool sets a wire name, so the
//! Host derives the name the model calls each by from its Lua id.
//!
//! The Lua prelude exports web.fetch_to_store for private article reads.
//! A Host configures search through startup settings or per-call resources.
//! The fetch policy is fixed.
//!
//! `cargo build -p plugin-web --release` writes `plugin_web.dll` on
//! Windows, `libplugin_web.so` on Linux, and `libplugin_web.dylib` on
//! macOS to `target/release`; that one file is what goes in a Host's
//! Plugin directory.
//!
//! # The fetch tool
//!
//! A call names a `url`. It may also name `max_chars`, the most
//! characters of text to answer; `raw`, which skips article
//! extraction; and `strip_links`, which unwraps HTML `<a>` elements
//! before rendering and truncation so anchor text stays as plain text
//! while images and the `url:` header remain intact. The tool sends one
//! GET request and chooses how to render the response from its
//! `Content-Type`. For an HTML page, it extracts the main article with
//! `readabilityrs` and renders it to markdown. When the call asks for
//! `raw`, `htmd` converts the whole page to markdown. It also does so
//! in place of the article when the article is empty, and when it is
//! too small a part of the page and the whole page fits in `max_chars`.
//! Any other text body, such as JSON, XML, or plain text, is decoded
//! and returned verbatim. Non-HTML responses ignore `raw` and
//! `strip_links`. The tool refuses every other type, and a response
//! that declares none.
//!
//! The answer is trusted output: header lines, then a blank line,
//! then the text. The header lines are `url:`, the final URL after
//! redirects cleaned by [`host_client::clean_web_url`] (which removes
//! `#fragment`, default `http:80` and `https:443` ports, and tracking
//! query parameters while keeping other query parameters); `truncated:`;
//! `extraction:`, how the text was made (adding
//! `, <kept> of <total> characters; set raw for the whole page` when
//! `readability` kept fewer characters than the whole-page rendering);
//! and, when an HTML page has a nonempty title, `title:`. The outbound
//! `GET` sends the caller's query string unchanged, and relative links
//! in HTML resolve against the cleaned final URL unless `strip_links`
//! drops hyperlinks. The text is cut at 40,000 characters, or at
//! `max_chars` when the call names fewer.
//!
//! A call fails as invalid arguments when its arguments do not match the
//! tool's parameters, and when the fetch policy can never fetch its URL:
//! one that does not parse, holds a user name or a password, names a
//! port outside the policy, has an IP address for its host, or resolves
//! to no address the policy allows. A call whose fetch task panics, or
//! whose page makes the rendering panic, fails with `web_fetch: the fetch
//! task did not finish`. Anything else that goes wrong is a soft failure
//! returned as trusted output for both callers, such as an HTTP error
//! status, a timeout, a refused redirect, a body over the size cap, or a
//! type the tool does not render. For hard failures represented by
//! `ToolError` (invalid arguments, policy-refused URLs, or a panicked
//! fetch task), a model call receives the error message as trusted
//! output, while a script call receives the `ToolError`.
//!
//! # The fetch policy
//!
//! The model supplies the URL, so the tool is the server-side request
//! forgery (SSRF) boundary between an untrusted argument and the
//! network. It enforces the built-in default fetch policy, and nothing a
//! Host or a prompt passes changes that policy:
//!
//! - The scheme is `https`, the port is 80 or 443, and the URL holds no
//!   user name and no password.
//! - The host is a name and never an IP address. Each address the name
//!   resolves to is checked as the connection is made, and one that is
//!   not public is dropped: loopback, private, link-local, and every
//!   other range in the table in `address.rs`. A name with no address
//!   left is refused.
//! - Each redirect is checked the same way before it is followed. At
//!   most 5 are followed, and none from `https` to `http`.
//! - A body over 8 MiB, counted after decompression, is refused. A body
//!   of flat text, such as `text/plain`, is cut there instead, because
//!   its start is still of use. A connection has 5 seconds to open, and
//!   a whole request has 20 seconds.
//!
//! # The search tool
//!
//! A call names a `query` of at most 400 characters. It may also name
//! `count`, the most results to answer, from 1 to 20; `max_snippets`,
//! the most extra snippets per result, from 0 to 3 (0 skips extra
//! snippets for lightweight title and description discovery; omitted uses
//! rank-tiered defaults); `freshness`, one
//! of `pd`, `pw`, `pm`, and `py`, for the past day, week, month, and
//! year; `country` and `search_lang`, a country code and a language
//! code; `safesearch`, one of `off`, `moderate`, and `strict`; and
//! `include_domains` and `exclude_domains`, each a list of at most 20
//! hostnames, which keep and drop the results from those hosts. The tool
//! refuses an argument it does not know.
//!
//! The tool calls [`host_client::WebSearchClient::search_filtered`], which sends
//! the validated search to Brave Web Search (`GET {base_url}/web/search`)
//! using the Host's `runvil/web-search` resource entry.
//! The client validates two-letter ASCII country codes, two- or
//! three-letter ASCII language codes, and multi-label domain names
//! before waiting to send, cleans HTML markup, character references, and
//! inline numeric footnote brackets, caps titles at 512 characters,
//! descriptions at 512 characters, and `extra_snippets` at 480 characters
//! each (truncating cleanly at sentence or word boundaries with `"..."`),
//! omits `site_name` when redundant with the host group, its first DNS
//! label, or the title suffix, canonicalizes result URLs with
//! [`host_client::clean_web_url`]
//! (removing `#fragment`, default ports, and tracking query parameters
//! such as `utm_*`, `fbclid`, `gclid`, and `srsltid`), and filters domains.
//! The Plugin rejects links that identify PDFs by path or download
//! parameters before the client deduplicates cleaned URLs, keeps up to
//! two results per site (grouping `www.` with its bare domain), stops
//! at `count`, deduplicates overlapping snippets within each hit and
//! against `description` (clearing `description` only when a surviving
//! snippet covers it), and applies `max_snippets` (defaulting by rank to
//! 2 snippets for results 1 through 3, 1 for results 4 through 6, and 0
//! for later results; 0 also omits `extra_snippets=true` on the wire).
//! Later hits in the same response can fill filtered places.
//!
//! The answer is trusted output: compact JSON holding an object with the
//! normalized `query` and a `results` array. Each result has a `title`,
//! a `url`, and a `description`, plus `age`, `site_name`, and
//! `extra_snippets` when present. An omitted `web` or `web.results`
//! section or an empty array gives an empty list. A present `web` must
//! be an object and its `results`, if present, must be an array. Null or
//! wrongly typed sections fail as malformed replies. The client skips
//! unusable entries inside a valid array.
//!
//! A call that fails says why in its message, and its kind is one of
//! four:
//!
//! - Invalid arguments, when the arguments fail schema or bound checks,
//!   or fail Brave's country, language, or domain checks. Schema and
//!   bound checks run before the resource entry is read.
//! - A transport failure, when the Host offers no web search, with
//!   `web_search: the host offers no web search right now`, when the
//!   request or response read fails, and when the 30-second exchange
//!   timeout expires (`web_search: request timed out`). The timer starts
//!   after the initial wait to send and includes retries.
//! - A backend failure, when Brave returns a non-success status, a body
//!   over 8 MiB, invalid UTF-8, or a malformed search reply. The failure for
//!   an error status quotes the upstream error body, cut at 2000 bytes,
//!   redacted of any `api_key`, and escaped of control characters, or
//!   says that the body could not be read.
//! - An other failure, when the Host's entry does not match the version 1
//!   Brave resource, with
//!   `web_search: expected a valid version 1 runvil/web-search entry with provider brave and api_key`,
//!   when a Brave key cannot be encoded in an HTTP header, and when the
//!   task of the search does not come to its end, with
//!   `web_search: the search task did not finish`.
//!
//! On a script call, these failures are returned as `ToolError` with
//! those kinds. On a model call, any failure is returned as trusted
//! output holding the error message.
//!
//! # Where a search goes
//!
//! The Host supplies a JSON settings object when the Plugin loads.
//! A nonempty object fixes the search settings for every Pack until
//! unload. Only its `runvil/web-search` entry is retained. If the object
//! contains only unrelated settings, search stays unavailable even if a
//! call supplies a valid key. With an empty startup object (`{}`), the
//! Plugin reads the resources supplied at the start of each call, so key
//! changes and removals take effect on the next call.
//!
//! Agent resolves settings once at application startup. Restart the Agent
//! daemon to apply key changes or removals across runs.
//!
//! The search tool reads the selected `runvil/web-search` entry via
//! [`host_client::WebSearchResource::from_resources_json`]. Version 1
//! configures Brave Web Search directly. Every Plugin receiving
//! these resources can read the key, so the Host must trust each one:
//!
//! ```text
//! {"runvil/web-search":{"api_key":"...","base_url":"https://api.search.brave.com/res/v1","max_rps":1.0,"provider":"brave","version":1}}
//! ```
//!
//! - `version` is 1 and `provider` is `"brave"`.
//! - `api_key` is required and sent in `X-Subscription-Token`.
//! - `base_url` is optional and defaults to
//!   `https://api.search.brave.com/res/v1`.
//! - `max_rps` is optional and defaults to `1.0` request per second.
//!
//! Each loaded [`Web`] owns one [`host_client::WebSearchClient`].
//! Packs across Hosts and prompts share its connection pools and one
//! limiter per Brave key. Every attempt, including a retry, respects the
//! key's spacing and cooldown. A new URL or rate preserves a wait already
//! in effect. A different key proceeds independently.
//! Switching back to the first key honors its remaining wait.
//!
//! When the selected settings omit `runvil/web-search`, fetch and
//! download work normally and search returns a transport error.
//!
//! The search client honors the system's proxy settings, read when the
//! Plugin loads (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`,
//! and Windows and macOS system proxy settings), whereas the fetch
//! client disables proxies. Brave requests follow up to 5 safe redirects and strip
//! `X-Subscription-Token` across any origin change.
//!
//! # Where a request runs
//!
//! The Host polls a tool call on a thread of its own, and that thread
//! has no context of the Plugin's tokio runtime. A library Plugin links
//! its own copy of tokio, so the Host's runtime is no help to it. An
//! HTTP client needs that context for its sockets, its timers, and its
//! host lookups, so a call does not send its request itself. It spawns
//! the fetch or the search as a task on the Plugin's runtime and awaits
//! the task's handle, which needs no context.
//!
//! While the request is in flight, the call is parked: its step ended
//! pending, and the Host sends the next step once the task ends, which
//! wakes the call. A call the Host abandons drops its future, which
//! aborts the task. Cancelling a queued search leaves the next send
//! available to other callers. A cooldown that Brave has already reported
//! still applies to that key.
//!
//! The runtime has two worker threads, which drive the sockets and the
//! timers of every request, and it starts more threads for blocking
//! work. Two things run on those: a host name is resolved there, and an
//! HTML page is rendered to markdown there. Rendering only computes, and
//! a large page takes seconds of it, so on a worker it would stall every
//! other request. A lookup or a rendering that has started cannot be
//! aborted, so it runs to its end even when its call is dropped.
//! Dropping the Plugin instance drops the runtime, which waits for every
//! one of its threads, so an unload returns only when each lookup and
//! each rendering that is in flight has ended.
//!
//! ## Invariants
//!
//! - Depends on `runvil-plugin-sdk`, `host-client`, and outside
//!   libraries alone; depends on no Engine, Harness, or `runvil-host`
//!   facade crate, and writes no `unsafe`.
//! - The `dll` feature exports `runvil_plugin`. A Host that links the
//!   crate in turns the feature off and hands
//!   `runvil_plugin_sdk::entry::<Web>` to the Harness.
//! - The fetch policy checks every URL that a model or a redirect names
//!   before a request goes to it, and every address a host name resolves
//!   to, on every hop. An address that is not public is refused unless
//!   the policy grants that exact host and address. A load uses the
//!   default policy alone, which grants none.
//! - No fetch sends an ambient identity on any hop. The fetch client has
//!   no proxy, no cookie store, no automatic `Referer` header, and no
//!   default credentials.
//! - No output and no failure names the address a host name resolved to,
//!   or the range that blocks it.
//! - A search validates the version 1 `runvil/web-search` entry before
//!   sending a request. Only an empty startup object enables per-call
//!   search resources.
//! - [`Web`] owns one [`host_client::WebSearchClient`], cloned into
//!   every Pack instance, so concurrent searches share its HTTP
//!   connection pools and one limiter per Brave key.
//! - Keys are never printed. `host-client` keeps `api_key` in
//!   `SecretString`, sends it only in `X-Subscription-Token`, strips it
//!   on cross-origin redirects, redacts it from upstream error
//!   bodies, and omits keys and endpoint URLs from `Debug` text and
//!   resource-parse failures.
//! - Every output of both tools is trusted. On a model call, any
//!   `ToolError` is mapped to trusted output with its message; on a
//!   script call, `ToolError` is returned as-is.
//! - The Plugin instance owns a tokio runtime with two worker threads,
//!   with I/O and time on, and every request, a fetch and a search
//!   alike, runs as a task on it. Dropping the instance drops the
//!   runtime, which joins its threads, so an unload leaves no thread
//!   behind.
//! - A call awaits the task of its request, and dropping the call aborts
//!   the task.
//! - An HTML page is rendered, and a host name is resolved, on a thread
//!   the runtime starts for blocking work, never on one of its two
//!   workers, which drive the sockets and the timers of every request.
//! - Production code keeps nothing in a `static`, so an unload frees
//!   everything the Plugin holds. The table of blocked ranges is a
//!   constant.
//! - `load` refuses when the fetch client, the search client, or the
//!   runtime cannot be built, and it never panics.

mod address;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the Plugin uses a fixed fetch policy, so only tests build a custom policy"
    )
)]
mod config;
mod error;
mod fetch;
#[expect(
    dead_code,
    unreachable_pub,
    reason = "embedded Brave search client ported from host-client"
)]
mod host_client;
#[cfg(test)]
mod mock_brave;
mod redirect;
mod resolver;
mod response;
mod search;
mod task;
mod url_policy;
mod web;

pub use crate::web::Web;

#[cfg(feature = "dll")]
runvil_plugin_sdk::export_plugin!(Web);
