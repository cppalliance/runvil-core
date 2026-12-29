//! The Host's Brave resource contract and the subscription token on redirects.

use std::sync::mpsc;

use crate::host_client::{DEFAULT_BRAVE_BASE_URL, WebSearchResource};
use axum::response::{IntoResponse, Redirect};
use axum::routing::get;
use axum::{Json, Router};
use runvil_plugin_sdk::{ToolError, ToolErrorKind};
use serde_json::json;

use crate::mock_brave::{KEY, MockServer, ROUTE, recording_brave, resources, search};
use crate::search::tool_error;

/// Local API root for parsing tests that never open a connection.
const BASE: &str = "http://127.0.0.1:52814/res/v1";

/// A key that no message and no `Debug` text may hold.
const SECRET: &str = "super-secret-token";

/// The failure of a search under a Host whose resources hold no entry.
fn no_web_search() -> ToolError {
    ToolError::new(
        ToolErrorKind::Transport,
        "web_search: the host offers no web search right now",
    )
}

/// The error for an invalid Brave resource.
fn invalid_entry() -> ToolError {
    ToolError::new(
        ToolErrorKind::Other,
        "web_search: expected a valid version 1 runvil/web-search entry with provider brave and api_key",
    )
}

/// The failure `resources` are refused with.
fn refused(resources: &str) -> ToolError {
    WebSearchResource::from_resources_json(resources)
        .map_err(tool_error)
        .expect_err("the resources must be refused")
}

#[test]
fn the_version_one_entry_round_trips_beside_other_host_resources() {
    let host = json!({
        "acme/other": {"version": 7},
        "runvil/web-search": {
            "version": 1, "provider": "brave", "api_key": "...", "base_url": BASE, "max_rps": 2.0
        }
    });
    let entry = WebSearchResource::from_resources_json(&host.to_string()).expect("the entry reads");
    assert_eq!(entry.version(), 1);
    assert_eq!(
        serde_json::to_value(&entry).expect("entry serializes"),
        host["runvil/web-search"]
    );
}

#[test]
fn retired_gateway_resources_are_rejected_before_sending() {
    for entry in [
        json!({"version": 1, "url": BASE}),
        json!({"version": 1, "url": BASE, "api_key": SECRET}),
        json!({"version": 1, "provider": "gateway", "url": BASE, "api_key": SECRET}),
    ] {
        assert_eq!(
            refused(&json!({"runvil/web-search": entry}).to_string()),
            invalid_entry()
        );
    }
}

#[test]
fn a_brave_entry_reads_with_its_provider_and_rejects_missing_keys_or_bad_pacing() {
    let default_brave = json!({
        "runvil/web-search": { "version": 1, "provider": "brave", "api_key": SECRET }
    });
    let parsed = WebSearchResource::from_resources_json(&default_brave.to_string())
        .expect("the Brave entry reads");
    assert_eq!(parsed.version(), 1);
    let serialized = serde_json::to_value(&parsed).expect("the Brave entry serializes");
    assert_eq!(
        serialized["base_url"].as_str(),
        Some(DEFAULT_BRAVE_BASE_URL)
    );

    for bad in [
        json!({ "version": 1, "base_url": BASE, "api_key": SECRET }),
        json!({ "version": 1, "provider": "brave", "api_key": null }),
        json!({ "version": 1, "provider": "brave" }),
        json!({ "version": 1, "provider": "brave", "api_key": "" }),
        json!({ "version": 1, "provider": "brave", "api_key": SECRET, "base_url": "  " }),
        json!({ "version": 1, "provider": "unknown", "api_key": SECRET }),
        json!({ "version": 1, "provider": "brave", "api_key": SECRET, "max_rps": 0.0 }),
    ] {
        let resources = json!({ "runvil/web-search": bad }).to_string();
        let err = refused(&resources);
        assert_eq!(err, invalid_entry());
        assert!(!err.message().contains(SECRET), "{err}");
    }
}

#[test]
fn resources_without_the_entry_fail_as_transport_with_the_message_word_for_word() {
    for resources in [
        "{}".to_owned(),
        // The entry of a resource with another name is not this one.
        json!({ "acme/web-search": { "version": 1, "provider": "brave", "base_url": BASE, "api_key": SECRET } })
            .to_string(),
        // Text that is not the JSON text of an object holds no entry.
        "null".to_owned(),
        "[]".to_owned(),
        String::new(),
        format!("not json, with {SECRET} in it"),
    ] {
        assert_eq!(refused(&resources), no_web_search());
    }
}

#[test]
fn an_entry_of_another_version_or_shape_fails_as_other_with_the_message_word_for_word() {
    for entry in [
        // Another version, in the shape of version 1 and in a later one.
        json!({ "version": 2, "provider": "brave", "base_url": BASE, "api_key": SECRET }),
        json!({ "version": 2, "endpoints": [BASE], "token": SECRET }),
        json!({ "version": 0, "provider": "brave", "api_key": SECRET }),
        // A version that is not the number 1.
        json!({ "version": "1", "provider": "brave", "api_key": SECRET }),
        json!({ "version": 1.5, "provider": "brave", "api_key": SECRET }),
        json!({ "version": -1, "provider": "brave", "api_key": SECRET }),
        json!({ "provider": "brave", "base_url": BASE, "api_key": SECRET }),
        // Version 1, and not its shape.
        json!({ "version": 1 }),
        json!({ "version": 1, "provider": "brave", "base_url": 52814, "api_key": SECRET }),
        json!({ "version": 1, "provider": "brave", "base_url": BASE, "api_key": 7 }),
        // An entry that is no object.
        json!(null),
        json!(SECRET),
        json!([1, BASE]),
    ] {
        let resources = json!({ "runvil/web-search": entry }).to_string();
        assert_eq!(refused(&resources), invalid_entry());
    }
}

#[test]
fn no_failure_and_no_debug_text_of_an_entry_holds_its_key_or_its_address() {
    let version_1 = resources(BASE, SECRET, 1.0);
    let entry = WebSearchResource::from_resources_json(&version_1).expect("the entry reads");
    let rendered = format!("{entry:?}");
    assert_eq!(rendered, "WebSearchResource { version: 1, .. }");

    let version_2 =
        json!({ "runvil/web-search": { "version": 2, "provider": "brave", "base_url": BASE, "api_key": SECRET } })
            .to_string();
    let read = WebSearchResource::from_resources_json(&version_2);
    for shown in [
        format!("{read:?}"),
        refused(&version_2).to_string(),
        refused(&format!("{version_1} trailing text")).to_string(),
    ] {
        assert!(
            !shown.contains(SECRET) && !shown.contains("52814"),
            "the text quotes the resources: {shown}"
        );
    }
}

/// A redirect can change the path but only the original origin may receive the key.
#[tokio::test]
async fn redirects_keep_the_subscription_token_only_on_the_same_origin() {
    for same_origin in [true, false] {
        let (send, seen) = mpsc::channel();
        let target = recording_brave(send, |_| {
            Json(json!({"web": {"results": []}})).into_response()
        });
        let (_other_server, router, location) = if same_origin {
            (
                None,
                Router::new().nest("/moved", target),
                format!("/moved{ROUTE}"),
            )
        } else {
            let other = MockServer::spawn(target).await;
            let location = format!("{}/web/search", other.base_url());
            (Some(other), Router::new(), location)
        };
        let mock = MockServer::spawn(router.route(
            ROUTE,
            get(move || async move { Redirect::temporary(&location) }),
        ))
        .await;
        let output = search(&mock.base_url(), json!({"query": "hi"}))
            .await
            .expect("follow redirect");
        assert_eq!(output.text(), r#"{"query":"hi","results":[]}"#);
        let request = seen.try_recv().expect("GET reached redirect target");
        let token = request.headers.get("x-subscription-token");
        if same_origin {
            assert!(token.is_some_and(|value| value == KEY));
        } else {
            assert!(token.is_none());
        }
        assert!(!request.headers.contains_key("authorization"));
        assert!(seen.try_recv().is_err());
    }
}
