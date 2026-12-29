//! Direct Brave search through the SDK's fake Host: resource parsing,
//! error mapping, key redaction, cancellation, unload and per-key pacing.
//!
//! Each mock server runs on a runtime the test owns, and the test's own
//! thread has none. So a search that reached a server can only have been
//! sent from the Plugin's runtime.

use std::collections::BTreeSet;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use runvil_plugin_sdk::sys::RV_OK;
use runvil_plugin_sdk::testing::{Call, Loaded, PackRun, ToolResult, load_with};
use runvil_plugin_sdk::{Caller, Plugin, ToolError, ToolErrorKind, ToolOutput};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use super::{Event, PACK, Reply, WAIT, Web, loaded, schema, serve_on_a_port};
use crate::mock_brave::{BraveRequest, MockServer, recording_brave, resources};

/// A Brave subscription key containing URL-special characters so raw and
/// percent-encoded forms differ; no error or `Debug` text may hold either.
const BRAVE_KEY: &str = "bsa-secret-key-99+/=";

/// A second subscription for runs started after a key change.
const ROTATED_KEY: &str = "bsa-rotated-key-17";

/// Runs one `search` call for `rust` on `pack` to its end, as the Harness
/// does.
fn search(pack: &PackRun<'_>) -> Result<ToolOutput, ToolError> {
    pack.call("search", &json!({ "query": "rust" }).to_string())
        .expect("the call follows the contract")
}

/// Runs one `search` call for `rust` on `pack` as a script caller.
fn search_as_script(pack: &PackRun<'_>) -> Result<ToolOutput, ToolError> {
    pack.start("search", &json!({ "query": "rust" }).to_string())
        .with_caller(Caller::Script)
        .run()
        .expect("the call follows the contract")
}

/// The failure of a search under a Host whose resources hold no entry.
fn no_web_search() -> ToolError {
    ToolError::new(
        ToolErrorKind::Transport,
        "web_search: the host offers no web search right now",
    )
}

/// A model reads the names of the parameters and which of them it must
/// send. The test of the tool itself pins the whole schema.
#[test]
fn the_search_tools_schema_reaches_the_host_as_json_text() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let schema = schema(&pack, "search");
    let properties: BTreeSet<&str> = schema["properties"]
        .as_object()
        .expect("the schema lists its properties")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        properties,
        BTreeSet::from([
            "count",
            "country",
            "exclude_domains",
            "freshness",
            "include_domains",
            "max_snippets",
            "query",
            "safesearch",
            "search_lang"
        ])
    );
    assert_eq!(schema["required"], json!(["query"]));
    assert_eq!(schema["additionalProperties"], json!(false));
}

#[test]
fn resources_without_the_entry_fail_a_search_as_transport_and_send_no_request() {
    let brave = BraveServer::start();
    let loaded = loaded();
    // A fake Host that is given no resources lends every call `{}`.
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    assert_eq!(search_as_script(&pack), Err(no_web_search()));
    assert_eq!(
        search(&pack),
        Ok(ToolOutput::trusted(no_web_search().message()))
    );

    for resources in [
        "{}".to_owned(),
        // A resource of another name is not the entry, though it names
        // the Brave endpoint.
        json!({ "acme/web-search": { "version": 1, "provider": "brave", "base_url": brave.base_url(), "api_key": BRAVE_KEY } })
            .to_string(),
    ] {
        let pack = loaded
            .new_pack(PACK)
            .expect("the Pack instance is made")
            .with_resources(resources);
        assert_eq!(search_as_script(&pack), Err(no_web_search()));
        assert_eq!(
            search(&pack),
            Ok(ToolOutput::trusted(no_web_search().message()))
        );
    }
    brave.assert_empty();
}

#[test]
fn startup_search_settings_override_changed_and_omitted_call_resources() {
    let startup = BraveServer::start();
    let later = BraveServer::start();
    let settings = resources(&startup.base_url(), BRAVE_KEY, 100.0);
    let loaded = load_with::<Web>(&settings).expect("load with startup search");
    let mut pack = loaded.new_pack(PACK).expect("create Pack");
    for call_resources in [
        resources(&later.base_url(), ROTATED_KEY, 100.0),
        resources(&later.base_url(), "another-key", 200.0),
        "{}".to_owned(),
    ] {
        pack = pack.with_resources(call_resources);
        search_as_script(&pack).expect("startup search still works");
        assert_eq!(startup.next(BRAVE_KEY).params["q"], "rust");
    }
    startup.assert_empty();
    later.assert_empty();
}

#[test]
fn unrelated_startup_settings_keep_search_unavailable_even_with_a_later_key() {
    let brave = BraveServer::start();
    let loaded = load_with::<Web>(r#"{"providers":{}}"#).expect("load with unrelated settings");
    let pack = brave.pack(&loaded, BRAVE_KEY, 100.0);
    assert_eq!(search_as_script(&pack), Err(no_web_search()));
    let pack = pack.with_resources("{}");
    assert_eq!(search_as_script(&pack), Err(no_web_search()));
    brave.assert_empty();
}

#[test]
fn empty_startup_settings_follow_key_rotation_and_removal_on_the_same_pack() {
    let brave = BraveServer::start();
    let loaded = load_with::<Web>("{}").expect("load with per-call resources");
    let mut pack = loaded.new_pack(PACK).expect("create Pack");
    for key in [BRAVE_KEY, ROTATED_KEY] {
        pack = pack.with_resources(resources(&brave.base_url(), key, 100.0));
        search_as_script(&pack).expect("search with the current key");
        assert_eq!(brave.next(key).params["q"], "rust");
    }
    let pack = pack.with_resources("{}");
    assert_eq!(search_as_script(&pack), Err(no_web_search()));
    brave.assert_empty();
}

#[test]
fn invalid_search_resources_fail_as_other_before_any_request() {
    let brave = BraveServer::start();
    let loaded = loaded();
    let base = brave.base_url();
    let message = "web_search: expected a valid version 1 runvil/web-search entry with provider brave and api_key";
    for entry in [
        json!({"version": 1, "url": base, "api_key": BRAVE_KEY}),
        json!({"version": 1, "provider": "gateway", "url": base, "api_key": BRAVE_KEY}),
        json!({"version": 2, "provider": "brave", "base_url": base, "api_key": BRAVE_KEY}),
        json!({"version": 1, "base_url": base, "api_key": BRAVE_KEY}),
        json!({"version": 1, "provider": "brave", "base_url": base}),
        json!({"version": 1, "provider": "brave", "base_url": base, "api_key": ""}),
    ] {
        let pack = loaded
            .new_pack(PACK)
            .expect("the Pack instance is made")
            .with_resources(json!({"runvil/web-search": entry}).to_string());
        assert_eq!(
            search_as_script(&pack),
            Err(ToolError::new(ToolErrorKind::Other, message))
        );
        assert_eq!(search(&pack), Ok(ToolOutput::trusted(message)));
    }
    brave.assert_empty();
}

#[test]
fn a_call_that_is_dropped_aborts_its_search_and_the_plugin_unloads() {
    let (port, events) = serve_on_a_port(Reply::Hold);
    let loaded = loaded();
    {
        let pack = loaded
            .new_pack(PACK)
            .expect("the Pack instance is made")
            .with_resources(resources(
                &format!("http://127.0.0.1:{port}/res/v1"),
                BRAVE_KEY,
                100.0,
            ));
        let mut call = pack.start("search", &json!({ "query": "rust" }).to_string());
        assert_eq!(
            call.step(),
            Ok(None),
            "the call is parked while the server holds its answer"
        );
        // The call gets no further step, so the request can only have
        // gone out from the Plugin's runtime while the call was parked.
        assert_eq!(
            events.recv_timeout(WAIT),
            Ok(Event::Requested),
            "the search runs while its call is parked"
        );
        drop(call);
        // Only the abort of the search's task closes the connection
        // before the deadline of the search does.
        assert_eq!(
            events.recv_timeout(WAIT),
            Ok(Event::Closed),
            "dropping the call aborts its search, which closes the connection"
        );
    }
    assert_eq!(loaded.unload(), RV_OK);
}

#[test]
fn a_model_call_maps_invalid_arguments_and_backend_errors_to_trusted_output() {
    let loaded = loaded();
    let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
    let bad_args = json!({ "query": "   " }).to_string();
    let bad_args_message = "web_search: query must not be empty";
    assert_eq!(
        pack.start("search", &bad_args)
            .with_caller(Caller::Script)
            .run(),
        Ok(Err(ToolError::new(
            ToolErrorKind::InvalidArguments,
            bad_args_message
        )))
    );
    assert_eq!(
        pack.call("search", &bad_args),
        Ok(Ok(ToolOutput::trusted(bad_args_message)))
    );

    let brave = BraveServer::start();
    let pack = brave.pack(&loaded, BRAVE_KEY, 100.0);
    let args = json!({ "query": "backend_error" }).to_string();
    let message = "web_search: backend returned 400: boom";
    assert_eq!(
        pack.start("search", &args)
            .with_caller(Caller::Script)
            .run(),
        Ok(Err(ToolError::new(ToolErrorKind::Backend, message)))
    );
    assert_eq!(
        pack.call("search", &args),
        Ok(Ok(ToolOutput::trusted(message)))
    );
    for _ in 0..2 {
        assert_eq!(brave.next(BRAVE_KEY).params["q"], "backend_error");
    }
    brave.assert_empty();
}

/// Canned Brave Web Search response with markup, entities, fragments,
/// default ports, tracking query parameters, a duplicate canonical URL,
/// five snippets (one over 480 characters), and three distinct hits across
/// `www.` and bare hostnames so `max_per_host = 2` fires.
fn brave_reply() -> Value {
    let long_snippet = format!("<em>Zero</em>-cost {}", "x".repeat(650));
    json!({
        "web": {
            "results": [
                {
                    "title": "<b>Rust</b> &amp; <em>Safety</em>",
                    "url": "https://www.rust-lang.org:443/learn?utm_source=brave&keep=1&fbclid=abc&srsltid=s1#getting-started",
                    "description": "Fast &mdash; reliable.",
                    "age": "2 days ago",
                    "extra_snippets": [
                        long_snippet,
                        "Second.",
                        "Third.",
                        "Fourth dropped.",
                        "Fifth dropped."
                    ]
                },
                {
                    "title": "Duplicate Learn Link",
                    "url": "https://www.rust-lang.org/learn?keep=1&msclkid=dup#other-anchor",
                    "description": "Same canonical URL; deduplicated before host cap."
                },
                {
                    "title": "Rust Tools",
                    "url": "https://rust-lang.org/tools?gclid=xyz#install",
                    "description": "Toolchain.",
                    "profile": { "name": "<b>Official Rust</b>" }
                },
                {
                    "title": "Rust Community",
                    "url": "https://www.rust-lang.org/community",
                    "description": "Third distinct hit in rust-lang.org host group."
                },
                {
                    "title": "Docs.rs",
                    "url": "https://docs.rs/tokio?utm_medium=referral#modules",
                    "description": "Crate docs."
                }
            ]
        }
    })
}

/// Use non-retryable statuses for deterministic error mapping and redaction.
fn brave_response(query: Option<&str>) -> Response {
    match query {
        Some("cooldown") => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "35")],
            format!("Slow down, {BRAVE_KEY}"),
        )
            .into_response(),
        Some("backend_error") => (StatusCode::BAD_REQUEST, "boom").into_response(),
        Some("leak_error") => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": format!(
                "Invalid token {BRAVE_KEY} and encoded bsa-secret-key-99%2B%2F%3D"
            )}})),
        )
            .into_response(),
        _ => Json(brave_reply()).into_response(),
    }
}

/// A mock Brave Web Search server running on its own tokio runtime.
struct BraveServer {
    seen: mpsc::Receiver<BraveRequest>,
    server: MockServer,
    /// Dropped last so the server task aborts before its runtime shuts down.
    _runtime: Runtime,
}

impl BraveServer {
    /// Starts the mock Brave server on a dedicated runtime.
    fn start() -> BraveServer {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("the test's runtime starts");
        let (send, seen) = mpsc::channel();
        let server = runtime.block_on(MockServer::spawn(recording_brave(send, brave_response)));
        BraveServer {
            seen,
            server,
            _runtime: runtime,
        }
    }

    /// The Brave API root (`http://ip:port/res/v1`) for `base_url`.
    fn base_url(&self) -> String {
        self.server.base_url()
    }

    /// A separate run of the same loaded Plugin with its own Host resources.
    fn pack<'a>(&self, plugin: &'a Loaded, key: &str, max_rps: f64) -> PackRun<'a> {
        plugin
            .new_pack(PACK)
            .expect("the Pack instance is made")
            .with_resources(resources(&self.base_url(), key, max_rps))
    }

    /// Check the credential at the server without printing it on failure.
    fn next(&self, key: &str) -> BraveRequest {
        let request = self
            .seen
            .recv_timeout(WAIT)
            .expect("the expected search should reach Brave within the mock's deadline");
        assert!(
            request
                .headers
                .get("x-subscription-token")
                .is_some_and(|v| v == key),
            "expected the direct Brave subscription token"
        );
        assert!(!request.headers.contains_key("authorization"));
        request
    }

    /// Check the actual send before waiting for the Host's result. If one
    /// key blocks another, the mock's watchdog ends the test promptly.
    fn search(&self, pack: &PackRun<'_>, key: &str, query: &str) -> ToolResult {
        let mut call = pack
            .start("search", &json!({ "query": query }).to_string())
            .with_caller(Caller::Script);
        let first = call.step().expect("start a search");
        assert_eq!(self.next(key).params["q"], query);
        finish_call(call, first)
    }

    /// Check the exact request count after calls have finished.
    fn assert_empty(&self) {
        assert!(matches!(
            self.seen.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
}

/// Completes a started `Call` whose initial step already ran.
fn finish_call(call: Call<'_>, first: Option<ToolResult>) -> ToolResult {
    match first {
        Some(done) => done,
        None => call.run().expect("the call follows the contract"),
    }
}

#[test]
fn a_direct_brave_search_cleans_results_caps_per_host_and_checks_brave_arguments() {
    let brave = BraveServer::start();
    let loaded = loaded();
    let pack = brave.pack(&loaded, BRAVE_KEY, 100.0);

    let bad_country = json!({ "query": "rust", "country": "USA" }).to_string();
    let bad_msg = "web_search: country must be two ASCII letters";
    assert_eq!(
        pack.start("search", &bad_country)
            .with_caller(Caller::Script)
            .run(),
        Ok(Err(ToolError::new(
            ToolErrorKind::InvalidArguments,
            bad_msg
        )))
    );
    assert_eq!(
        pack.call("search", &bad_country),
        Ok(Ok(ToolOutput::trusted(bad_msg)))
    );
    brave.assert_empty();

    let args = json!({
        "query": "rust",
        "count": 4,
        "freshness": "pw",
        "country": "US",
        "search_lang": "en",
        "safesearch": "strict"
    });
    let output = pack
        .call("search", &args.to_string())
        .expect("the call follows the contract")
        .expect("the Brave search succeeds");
    assert!(output.is_trusted());
    let parsed: Value = serde_json::from_str(output.text()).expect("compact JSON output");
    assert_eq!(parsed["query"], "rust");
    let results = parsed["results"].as_array().expect("results array");
    assert_eq!(
        results.len(),
        3,
        "duplicate URL is dropped first, then max_per_host = 2 groups www.rust-lang.org with rust-lang.org"
    );
    assert_eq!(results[0]["title"], "Rust & Safety");
    assert_eq!(results[0]["url"], "https://www.rust-lang.org/learn?keep=1");
    assert_eq!(results[0]["description"], "Fast \u{2014} reliable.");
    assert!(
        results[0].get("site_name").is_none(),
        "redundant host fallback site_name is omitted"
    );
    let snippets = results[0]["extra_snippets"]
        .as_array()
        .expect("extra_snippets array");
    assert_eq!(snippets.len(), 2, "rank #1 keeps at most 2 extra snippets");
    assert_eq!(
        snippets[0].as_str().expect("first snippet").chars().count(),
        480,
        "each snippet is capped at 480 characters"
    );
    assert!(
        snippets[0]
            .as_str()
            .expect("first snippet")
            .starts_with("Zero-cost ")
    );
    assert!(
        snippets[0]
            .as_str()
            .expect("first snippet")
            .ends_with("...")
    );
    assert_eq!(snippets[1], "Second.");
    assert_eq!(results[1]["url"], "https://rust-lang.org/tools");
    assert_eq!(results[1]["site_name"], "Official Rust");
    assert_eq!(results[2]["url"], "https://docs.rs/tokio");
    assert!(
        results[2].get("site_name").is_none(),
        "redundant host fallback site_name is omitted"
    );

    let recorded = brave.next(BRAVE_KEY);
    assert_eq!(recorded.params["count"], "12");
    assert_eq!(recorded.params["extra_snippets"], "true");
    brave.assert_empty();
}

#[test]
fn no_debug_text_and_no_failure_holds_the_brave_api_key() {
    let brave = BraveServer::start();
    let loaded = loaded();
    let pack = brave.pack(&loaded, BRAVE_KEY, 100.0);
    let answered = search(&pack);
    assert_eq!(brave.next(BRAVE_KEY).params["q"], "rust");

    let leak_args = json!({ "query": "leak_error" }).to_string();
    let auth_script = pack
        .start("search", &leak_args)
        .with_caller(Caller::Script)
        .run()
        .expect("the call follows the contract");
    let auth_err = auth_script
        .as_ref()
        .expect_err("a 401 from Brave fails the search");
    assert_eq!(auth_err.kind(), ToolErrorKind::Backend);
    assert!(auth_err.message().contains("<redacted>"));
    let auth_model = pack
        .call("search", &leak_args)
        .expect("the call follows the contract");

    let version_2 = json!({
        "runvil/web-search": { "version": 2, "provider": "brave", "api_key": BRAVE_KEY }
    });
    let other_version = loaded
        .new_pack(PACK)
        .expect("the Pack instance is made")
        .with_resources(version_2.to_string());
    let refused = search_as_script(&other_version);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port binds");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let gone = loaded
        .new_pack(PACK)
        .expect("the Pack instance is made")
        .with_resources(resources(
            &format!("http://127.0.0.1:{port}/private-deployment/res/v1"),
            BRAVE_KEY,
            100.0,
        ));
    let failed = search_as_script(&gone);
    assert_eq!(
        failed,
        Err(ToolError::new(
            ToolErrorKind::Transport,
            "web_search: request failed"
        ))
    );

    let in_flight = pack.start("search", &json!({ "query": "rust" }).to_string());
    let web = Web::load("{}").expect("the Plugin loads");
    for shown in [
        format!("{loaded:?}"),
        format!("{pack:?}"),
        format!("{other_version:?}"),
        format!("{gone:?}"),
        format!("{in_flight:?}"),
        format!("{answered:?}"),
        format!("{auth_script:?}"),
        format!("{auth_model:?}"),
        format!("{refused:?}"),
        format!("{failed:?}"),
        format!("{web:?}"),
    ] {
        assert!(!shown.contains("bsa-secret-key-99"));
        assert!(!shown.contains("private-deployment"));
    }
}

#[test]
fn concurrent_searches_across_packs_of_one_plugin_share_the_rate_limiter() {
    let brave = BraveServer::start();
    let loaded = loaded();
    let a = brave.pack(&loaded, BRAVE_KEY, 5.0);
    let b = brave.pack(&loaded, BRAVE_KEY, 5.0);
    let queries = ["q1", "q2", "q3", "q4", "q5"];
    let calls = [&a, &b, &a, &b, &a]
        .into_iter()
        .zip(queries)
        .map(|(pack, query)| {
            pack.start("search", &json!({ "query": query }).to_string())
                .with_caller(Caller::Script)
        });
    let start = Instant::now();
    let pending: Vec<_> = calls
        .map(|mut call| {
            let first = call.step().expect("start the search");
            (call, first)
        })
        .collect();
    for (call, first) in pending {
        finish_call(call, first).expect("the search succeeds");
    }

    // A slow mock can observe two well-spaced sends close together. Check
    // each earliest possible arrival from before the first admission.
    let mut received = BTreeSet::new();
    for slot in 0..5 {
        let request = brave.next(BRAVE_KEY);
        assert!(request.arrived >= start + Duration::from_millis(slot * 200));
        received.insert(request.params["q"].clone());
    }
    assert_eq!(received, BTreeSet::from(queries.map(str::to_owned)));
    brave.assert_empty();
}

#[test]
fn a_faster_rate_and_new_base_url_preserve_the_same_brave_keys_wait() {
    let original = BraveServer::start();
    let changed = BraveServer::start();
    let loaded = loaded();
    let first = original.pack(&loaded, BRAVE_KEY, 2.0);
    let second = changed.pack(&loaded, BRAVE_KEY, 100.0);
    let start = Instant::now();
    search_as_script(&first).expect("original search");
    search_as_script(&second).expect("search with changed settings");
    original.next(BRAVE_KEY);
    assert!(changed.next(BRAVE_KEY).arrived >= start + Duration::from_millis(500));
    original.assert_empty();
    changed.assert_empty();
}

#[test]
fn distinct_brave_keys_at_the_same_endpoint_have_independent_spacing() {
    let brave = BraveServer::start();
    let loaded = loaded();
    // Both intervals are 50 seconds, much longer than the mock's normal
    // watchdog. A shared slot would park B until A's interval expires.
    let a = brave.pack(&loaded, BRAVE_KEY, 0.02);
    let b = brave.pack(&loaded, ROTATED_KEY, 0.02);
    brave.search(&a, BRAVE_KEY, "first").expect("A succeeds");
    brave
        .search(&b, ROTATED_KEY, "rotated")
        .expect("B succeeds");
    brave.assert_empty();
}

#[test]
fn rotating_back_to_a_cooling_brave_key_waits_even_after_settings_change() {
    let original = BraveServer::start();
    let changed = BraveServer::start();
    let loaded = loaded();
    let a = original.pack(&loaded, BRAVE_KEY, 100.0);
    let b = original.pack(&loaded, ROTATED_KEY, 100.0);
    let back_to_a = changed.pack(&loaded, BRAVE_KEY, 200.0);
    let error = original
        .search(&a, BRAVE_KEY, "cooldown")
        .expect_err("a 35-second delay exceeds the retry threshold");
    assert_eq!(error.kind(), ToolErrorKind::Backend);
    assert!(error.message().contains("<redacted>"));
    assert!(!error.message().contains(BRAVE_KEY));
    original.assert_empty();

    original
        .search(&b, ROTATED_KEY, "first")
        .expect("B succeeds during A's cooldown");
    let mut waiting = back_to_a.start("search", r#"{"query":"waiting"}"#);
    assert_eq!(waiting.step(), Ok(None));
    original
        .search(&b, ROTATED_KEY, "second")
        .expect("B still succeeds with A queued");
    original.assert_empty();
    // Observe only the start of the 35-second cooldown. Even the slower
    // of the two normal intervals for A would expire in 10 ms.
    assert!(
        matches!(
            changed.seen.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "A sent during its cooldown after a key, endpoint and rate change"
    );
    assert_eq!(waiting.step(), Ok(None));
    for shown in [
        format!("{waiting:?}"),
        format!("{b:?}"),
        format!("{error:?}"),
    ] {
        assert!(!shown.contains(BRAVE_KEY));
        assert!(!shown.contains(ROTATED_KEY));
    }
    drop(waiting);
    changed.assert_empty();
}
