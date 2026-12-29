//! Search schema, argument validation, Brave query parameters, rendered
//! results and failure of a search whose task is lost.

use std::sync::mpsc;

use axum::Json;
use axum::response::IntoResponse;
use crate::host_client::WebSearchClient;
use runvil_plugin_sdk::{ToolError, ToolErrorKind};
use serde_json::Value;

use super::{MAX_COUNT, MAX_DOMAINS, MAX_QUERY_LEN, MAX_SNIPPETS, MAX_STRING_LEN, WebSearch};
use crate::mock_brave::{BraveRequest, KEY, MockServer, recording_brave, resources, search, tool};

/// A Brave endpoint that records each request and answers with `results`.
async fn brave_answering(results: Value) -> (MockServer, mpsc::Receiver<BraveRequest>) {
    let (send, seen) = mpsc::channel();
    let reply = Json(serde_json::json!({"web": {"results": results}}));
    let mock = MockServer::spawn(recording_brave(send, move |_| {
        reply.clone().into_response()
    }))
    .await;
    (mock, seen)
}

/// A rejected argument must fail before any request reaches Brave.
async fn refused(args: Value) -> String {
    let (mock, seen) = brave_answering(serde_json::json!([])).await;
    let err = search(&mock.base_url(), args)
        .await
        .expect_err("invalid arguments must be refused");
    assert!(seen.try_recv().is_err(), "invalid arguments reached Brave");
    assert_eq!(err.kind(), ToolErrorKind::InvalidArguments);
    err.message().to_owned()
}

#[tokio::test]
async fn the_description_and_schema_are_stable_and_faithful() {
    let tool = tool();

    assert_eq!(
        tool.description(),
        "Search the web and return a list of results (title, url, description)."
    );
    assert_eq!(
        tool.parameters_schema(),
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
    );
}

#[tokio::test]
async fn brave_receives_the_validated_arguments_as_its_request() {
    let (mock, seen) = brave_answering(serde_json::json!([])).await;
    search(
        &mock.base_url(),
        serde_json::json!({
            "query": "hi",
            "count": 3,
            "max_snippets": 3,
            "freshness": "pw",
            "country": "de",
            "search_lang": "en",
            "safesearch": "strict",
            "include_domains": ["e.com"],
            "exclude_domains": ["g.com"]
        }),
    )
    .await
    .expect("a fully-specified valid request should succeed");

    let request = seen.try_recv().expect("Brave received the search");
    assert!(
        request
            .headers
            .get("x-subscription-token")
            .is_some_and(|token| token == KEY)
    );
    assert!(!request.headers.contains_key("authorization"));
    let params = request.params;
    assert_eq!(params["q"], "hi");
    assert_eq!(params["count"], "9");
    assert_eq!(params["freshness"], "pw");
    assert_eq!(params["country"], "de");
    assert_eq!(params["search_lang"], "en");
    assert_eq!(params["safesearch"], "strict");
    assert_eq!(params["extra_snippets"], "true");
    assert!(!params.contains_key("include_domains"));
    assert!(!params.contains_key("exclude_domains"));
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn omitted_null_and_empty_options_produce_the_same_brave_request() {
    let (mock, seen) = brave_answering(serde_json::json!([])).await;
    for args in [
        serde_json::json!({ "query": "hi" }),
        serde_json::json!({
            "query": "hi",
            "count": null,
            "max_snippets": null,
            "freshness": null,
            "country": null,
            "search_lang": null,
            "safesearch": null,
            "include_domains": null,
            "exclude_domains": null
        }),
        serde_json::json!({ "query": "hi", "include_domains": [], "exclude_domains": [] }),
    ] {
        search(&mock.base_url(), args.clone())
            .await
            .unwrap_or_else(|error| panic!("the search must succeed: {args}: {error}"));
    }

    let requests: Vec<_> = seen.try_iter().map(|request| request.params).collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["q"], "hi");
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[0], requests[2]);
}

#[tokio::test]
async fn results_render_as_trusted_compact_json_with_optional_fields_and_defaults() {
    let (mock, _seen) = brave_answering(serde_json::json!([
        {
            "title": "Rust",
            "url": "https://www.rust-lang.org/",
            "description": "A language.",
            "age": "2 days ago",
            "profile": {"name": "Rust project"},
            "extra_snippets": ["Fast.", "Safe."],
            "rank": 1
        },
        { "url": "https://e.com/" }
    ]))
    .await;
    let output = search(&mock.base_url(), serde_json::json!({ "query": "rust" }))
        .await
        .expect("Brave results render");
    assert!(output.is_trusted());
    assert_eq!(
        output.text(),
        concat!(
            r#"{"query":"rust","results":["#,
            r#"{"title":"Rust","url":"https://www.rust-lang.org/","description":"A language.","#,
            r#""age":"2 days ago","site_name":"Rust project","extra_snippets":["Fast.","Safe."]},"#,
            r#"{"title":"","url":"https://e.com/","description":""}"#,
            "]}"
        )
    );
}

#[tokio::test]
async fn domain_filters_and_blank_urls_drop_only_unusable_results() {
    let (mock, _seen) = brave_answering(serde_json::json!([
        {"url": "  "}, {"url": "https://other.org/"},
        {"url": "https://skip.example.com/"}, {"url": "https://example.com/"}
    ]))
    .await;
    let output = search(&mock.base_url(), serde_json::json!({
        "query": "hi", "include_domains": ["example.com"], "exclude_domains": ["skip.example.com"]
    })).await.expect("valid hits survive filtering");
    let parsed: Value = serde_json::from_str(output.text()).expect("JSON output");
    let hits = parsed["results"].as_array().expect("results");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["url"], "https://example.com/");
}

#[tokio::test]
async fn rejects_missing_query() {
    assert_eq!(
        refused(serde_json::json!({ "count": 3 })).await,
        "web_search: invalid arguments"
    );
    // Arguments that are no value at all hold no query.
    assert_eq!(
        refused(serde_json::json!(null)).await,
        "web_search: invalid arguments"
    );
}

#[tokio::test]
async fn rejects_empty_and_oversized_query() {
    assert_eq!(
        refused(serde_json::json!({ "query": "   " })).await,
        "web_search: query must not be empty"
    );
    let long = "x".repeat(MAX_QUERY_LEN + 1);
    assert_eq!(
        refused(serde_json::json!({ "query": long })).await,
        "web_search: query exceeds 400 characters"
    );
}

#[tokio::test]
async fn rejects_unknown_fields_and_bad_optional_types() {
    // Unknown field. The message names no field: it is the same text for
    // every argument that does not deserialize.
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "nonsense": 1 })).await,
        "web_search: invalid arguments"
    );
    // Wrong type for count.
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "count": "five" })).await,
        "web_search: invalid arguments"
    );
    // Out-of-range count.
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "count": MAX_COUNT + 1 })).await,
        "web_search: count must be between 1 and 20"
    );
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "count": 0 })).await,
        "web_search: count must be between 1 and 20"
    );
    // Unknown enum values.
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "freshness": "yesterday" })).await,
        "web_search: invalid arguments"
    );
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "safesearch": "maybe" })).await,
        "web_search: invalid arguments"
    );
}

#[tokio::test]
async fn rejects_blank_and_oversized_country_and_language_codes() {
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "country": " " })).await,
        "web_search: country must be 1..=128 characters"
    );
    let long = "x".repeat(MAX_STRING_LEN + 1);
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "search_lang": long })).await,
        "web_search: search_lang must be 1..=128 characters"
    );
}

#[tokio::test]
async fn rejects_invalid_domain_lists() {
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "include_domains": ["ok.com", "bad/host"] }))
            .await,
        "web_search: include_domains contains an invalid hostname"
    );
    let many: Vec<String> = (0..30).map(|i| format!("h{i}.com")).collect();
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "exclude_domains": many })).await,
        "web_search: exclude_domains may list at most 20 hostnames"
    );
    // A hostname that is blank, holds whitespace, or is too long.
    let long = "x".repeat(MAX_STRING_LEN + 1);
    for domain in ["", "a b.com", long.as_str()] {
        assert_eq!(
            refused(serde_json::json!({ "query": "hi", "exclude_domains": [domain] })).await,
            "web_search: exclude_domains contains an invalid hostname",
            "{domain:?}"
        );
    }
}

/// The arguments are checked before the entry is read, so a call the tool
/// refuses fails the same way under a Host with no web search.
#[tokio::test]
async fn arguments_are_validated_before_the_entry_is_read() {
    let tool = tool();
    assert_eq!(
        tool.call(serde_json::json!({ "query": " " }), "{}").await,
        Err(ToolError::new(
            ToolErrorKind::InvalidArguments,
            "web_search: query must not be empty"
        ))
    );
    assert_eq!(
        tool.call(serde_json::json!({ "query": "hi" }), "{}").await,
        Err(ToolError::new(
            ToolErrorKind::Transport,
            "web_search: the host offers no web search right now"
        ))
    );
    let bad_country = serde_json::json!({ "query": "hi", "country": "USA" });
    let (mock, seen) = brave_answering(serde_json::json!([])).await;
    let valid_res = serde_json::json!({
        crate::host_client::WEB_SEARCH_RESOURCE: {
            "version": 1,
            "provider": "brave",
            "api_key": "test-key",
            "base_url": mock.base_url(),
            "max_rps": 100.0
        }
    })
    .to_string();
    let broken_res = serde_json::json!({
        crate::host_client::WEB_SEARCH_RESOURCE: {
            "version": 1,
            "provider": "brave",
            "api_key": "test-key",
            "base_url": "ftp://invalid.example"
        }
    })
    .to_string();
    for resources in ["{}", broken_res.as_str(), valid_res.as_str()] {
        assert_eq!(
            tool.call(bad_country.clone(), resources).await,
            Err(ToolError::new(
                ToolErrorKind::InvalidArguments,
                "web_search: country must be two ASCII letters"
            )),
            "resources={resources}"
        );
    }
    assert!(seen.try_recv().is_err());
}

/// A runtime that has shut down drops a task as it is spawned, which is
/// how a search task is lost without a panic of its own.
#[tokio::test]
async fn a_call_whose_search_task_is_lost_fails_as_other_and_says_so() {
    let gone = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime builds");
    let handle = gone.handle().clone();
    gone.shutdown_background();
    let client = WebSearchClient::try_new().expect("the search client builds");
    let tool = WebSearch::new(client, handle);

    let (mock, seen) = brave_answering(serde_json::json!([])).await;
    assert_eq!(
        tool.call(
            serde_json::json!({ "query": "hi" }),
            &resources(&mock.base_url(), KEY, 100.0)
        )
        .await,
        Err(ToolError::new(
            ToolErrorKind::Other,
            "web_search: the search task did not finish"
        ))
    );
    assert!(seen.try_recv().is_err(), "a lost task sends no request");
}

#[path = "search-tests-brave.rs"]
mod brave;
#[path = "search-tests-responses.rs"]
mod responses;

#[tokio::test]
async fn pdf_links_leave_the_requested_result_and_site_slots_for_the_next_article() {
    let pdf = serde_json::json!({"url":"https://example.com/first.pdf"});
    let download = serde_json::json!({"url":"https://example.com/report?format=pdf"});
    let article = serde_json::json!({"url":"https://example.com/article"});
    for candidates in [
        serde_json::json!([pdf, article]),
        serde_json::json!([pdf, download, article]),
    ] {
        let (mock, seen) = brave_answering(candidates).await;
        let output = search(
            &mock.base_url(),
            serde_json::json!({"query":"report","count":1}),
        )
        .await
        .expect("search");
        let data: Value = serde_json::from_str(output.text()).expect("result");
        let hits = data["results"].as_array().expect("list");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["url"], "https://example.com/article");
        assert_eq!(seen.try_recv().expect("one request").params["count"], "3");
        assert!(seen.try_recv().is_err());
    }
}

#[tokio::test]
async fn search_omits_pdf_files_preserving_other_hits_in_order() {
    let (mock, _seen) = brave_answering(serde_json::json!([
        {"url":"https://a.example/filing.PdF?tracking=1#page=4"},
        {"url":"https://b.example/pdf-guide","title":"PDF files explained"},
        {"url":"https://c.example/document%2epdf"},
        {"url":"https://d.example/download?file=brief%2EPDF"},
        {"url":"https://e.example/report?format=pdf"},
        {"url":"https://f.example/paper.pdf.html"},
        {"url":"https://g.example/facts.pdf"}
    ]))
    .await;
    let output = search(
        &mock.base_url(),
        serde_json::json!({"query":"filing","count":10}),
    )
    .await
    .expect("search");
    let data: Value = serde_json::from_str(output.text()).expect("result");
    let hits = data["results"].as_array().expect("list");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["url"], "https://b.example/pdf-guide");
    assert_eq!(hits[1]["url"], "https://f.example/paper.pdf.html");
}

#[tokio::test]
async fn max_snippets_controls_the_wire_flag_and_per_result_snippet_caps() {
    let candidates: Vec<Value> = ['a', 'b', 'c', 'd', 'e', 'f', 'g']
        .into_iter()
        .enumerate()
        .map(|(i, host)| {
            serde_json::json!({
                "title": format!("Hit {}", i + 1),
                "url": format!("https://{host}.example/page"),
                "description": format!("Distinct description {}.", i + 1),
                "extra_snippets": ["Alpha detail.", "Beta detail.", "Gamma detail."]
            })
        })
        .collect();
    let (mock, seen) = brave_answering(Value::Array(candidates)).await;

    let cases = [
        (
            serde_json::json!({ "query": "hi" }),
            Some("true"),
            [2, 2, 2, 1, 1, 1, 0],
        ),
        (
            serde_json::json!({ "query": "hi", "max_snippets": null }),
            Some("true"),
            [2, 2, 2, 1, 1, 1, 0],
        ),
        (
            serde_json::json!({ "query": "hi", "max_snippets": 0 }),
            None,
            [0, 0, 0, 0, 0, 0, 0],
        ),
        (
            serde_json::json!({ "query": "hi", "max_snippets": 1 }),
            Some("true"),
            [1, 1, 1, 1, 1, 1, 1],
        ),
        (
            serde_json::json!({ "query": "hi", "max_snippets": 2 }),
            Some("true"),
            [2, 2, 2, 2, 2, 2, 2],
        ),
        (
            serde_json::json!({ "query": "hi", "max_snippets": 3 }),
            Some("true"),
            [3, 3, 3, 3, 3, 3, 3],
        ),
    ];

    for (args, expected_flag, expected_counts) in cases {
        let output = search(&mock.base_url(), args.clone())
            .await
            .expect("valid max_snippets search should succeed");
        let request = seen.try_recv().expect("Brave received the request");
        assert_eq!(
            request.params.get("extra_snippets").map(String::as_str),
            expected_flag,
            "args={args}"
        );
        let parsed: Value = serde_json::from_str(output.text()).expect("JSON output");
        let hits = parsed["results"].as_array().expect("results");
        let counts: Vec<usize> = hits
            .iter()
            .map(|hit| {
                hit.get("extra_snippets")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
            })
            .collect();
        assert_eq!(counts, expected_counts, "args={args}");
        for (i, hit) in hits.iter().enumerate() {
            assert_eq!(
                hit["description"],
                format!("Distinct description {}.", i + 1)
            );
        }
    }
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn rejects_invalid_max_snippets() {
    assert_eq!(
        refused(serde_json::json!({ "query": "hi", "max_snippets": MAX_SNIPPETS + 1 })).await,
        "web_search: max_snippets must be between 0 and 3"
    );
    for bad in [
        serde_json::json!(-1),
        serde_json::json!("2"),
        serde_json::json!(1.5),
    ] {
        assert_eq!(
            refused(serde_json::json!({ "query": "hi", "max_snippets": bad })).await,
            "web_search: invalid arguments",
            "max_snippets={bad}"
        );
    }
}
