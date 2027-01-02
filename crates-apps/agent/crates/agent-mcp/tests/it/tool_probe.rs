//! A paid check and subsequent live requests share one daemon's evidence.

use std::io::Write as _;
use std::sync::mpsc;

use agent_auth::{CredentialStore, Dialect};
use agent_mcp::{ServeOptions, ServerHandle, start_server};
use runvil_context::{InferenceBroker as _, InferenceRequest, SharedItem};
use runvil_host::client::{
    GatewayBroker, GatewayConfig, GatewayErrorResponse, InferWireRequest, ROUTE_INFER,
};
use runvil_types::{
    ErrorFact, InferenceOptions, MessageBlock, MessageRole, ModelId, SecretString, ToolCall,
    ToolOffer,
};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    MockHttp, call_tool, http_ok, init_session, loopback_client, read_req, run_isolated_jobs,
};

const MODEL: &str = "lab/reviewer";
const KEY: &str = "synthetic-first-key";
const ROTATED: &str = "synthetic-second-key";

fn isolated(test: &str) -> bool {
    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_some() {
        return true;
    }
    run_isolated_jobs(&format!("tool_probe::{test}"), |calls| {
        assert!(calls.is_empty(), "unexpected fallback provider traffic");
    });
    false
}

struct Fixture {
    handle: ServerHandle,
    mock: MockHttp,
    calls: mpsc::Receiver<String>,
    store: CredentialStore,
}

fn configure(store: &CredentialStore, mock: &MockHttp, title: &str, path: &str, key: &str) {
    store
        .upsert_custom_endpoint(
            "lab",
            title,
            &format!("http://{}{path}", mock.addr),
            Dialect::OpenAi,
            Some(key),
        )
        .expect("configure local provider");
}

fn tool_request(model: ModelId) -> InferenceRequest {
    InferenceRequest::new(
        model,
        vec![SharedItem::user("Review the draft")],
        vec![ToolOffer {
            name: "lookup".into(),
            description: "Look up a fact".into(),
            input_schema: json!({"type":"object","properties":{}}),
        }],
        InferenceOptions::default(),
    )
    .expect("tool request")
}

impl Fixture {
    async fn start(home: &TempDir) -> Self {
        let (send, calls) = mpsc::channel();
        let mock = MockHttp::start(move |mut stream| {
            let Some(raw) = read_req(&mut stream) else {
                return;
            };
            let (_, body) = raw.split_once("\r\n\r\n").expect("HTTP request");
            let request: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            send.send(raw).expect("record provider traffic");
            if request["tools"][0]["function"]["name"] == "ping" {
                let body = r#"{"error":{"code":"unsupported_parameter","param":"tools"}}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            } else {
                let reply = json!({"id":"chat-1","choices":[{
                    "index":0, "delta":{"content":"accepted"}, "finish_reason":"stop"
                }]});
                let _ = stream.write_all(&http_ok(
                    "text/event-stream",
                    &format!("data: {reply}\n\ndata: [DONE]\n\n"),
                ));
            }
        });
        let dir = home.path().join("creds");
        let store = CredentialStore::open_vault_only(dir.clone());
        configure(&store, &mock, "Lab", "/v1", KEY);
        let handle = start_server(ServeOptions {
            port: 0,
            credentials_dir: Some(dir),
            publish_daemon_file: false,
            ..ServeOptions::default()
        })
        .await
        .expect("start daemon");
        Self {
            handle,
            mock,
            calls,
            store,
        }
    }

    fn only_call(&self, path: &str, key: &str, model: &str) -> Value {
        let raw = self.calls.try_recv().expect("one provider request");
        self.assert_quiet();
        let (headers, body) = raw.split_once("\r\n\r\n").expect("request");
        assert!(headers.starts_with(&format!("POST {path}/chat/completions ")));
        let expected = format!("Bearer {key}");
        assert!(headers.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("authorization") && value.trim() == expected
            })
        }));
        let request: Value = serde_json::from_str(body).expect("chat request");
        assert_eq!(request["model"], model);
        request
    }

    fn assert_quiet(&self) {
        assert!(matches!(
            self.calls.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    async fn probe_report(&self) -> Value {
        let report: Value = loopback_client()
            .post(format!("{}/runvil/v1/probe-tools", self.handle.base_url()))
            .bearer_auth(self.handle.daemon_token())
            .json(&json!({"model":MODEL,"allow_charge":true}))
            .send()
            .await
            .expect("submit authorized check")
            .error_for_status()
            .expect("completed check")
            .json()
            .await
            .expect("probe report");
        assert_eq!(report["model"], MODEL);
        assert_eq!(report["outcome"], "unsupported", "{report}");
        report
    }

    async fn probe(&self, path: &str, key: &str) {
        assert_eq!(self.probe_report().await["cached"], false);
        let sent = self.only_call(path, key, "reviewer");
        assert_eq!(sent["tools"][0]["function"]["name"], "ping");
    }

    async fn assert_rejected(&self, request: InferenceRequest) {
        let response = loopback_client()
            .post(format!("{}{ROUTE_INFER}", self.handle.base_url()))
            .bearer_auth(self.handle.daemon_token())
            .json(&InferWireRequest::new(request, false))
            .send()
            .await
            .expect("submit inference");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let envelope: GatewayErrorResponse = response.json().await.expect("gateway error");
        let error = envelope.error;
        assert_eq!(error.facts[&ErrorFact::Reason], "unsupported_setting");
        assert!(error.message.contains("rejected tools"), "{error}");
        self.assert_quiet();
    }

    async fn stop(self) {
        self.handle.shutdown().await;
        self.mock.stop();
    }
}

#[tokio::test]
async fn one_rejection_blocks_two_mcp_runs_but_not_text_or_other_settings() {
    if !isolated("one_rejection_blocks_two_mcp_runs_but_not_text_or_other_settings") {
        return;
    }
    let home = TempDir::new().expect("temporary home");
    let fixture = Fixture::start(&home).await;
    fixture.probe("/v1", KEY).await;
    let client = loopback_client();
    let (sid, _) = init_session(&client, &fixture.handle).await;
    let run = |id, lua: &str, binding: Value| {
        let source = format!(
            "---\nname: review\ndescription: Review a draft\nrunvil: 0\n\
             models:\n  reviewer: {{requires: [no-tools]}}\n---\n\n\
             ## Review\n\n```lua\n{lua}\n```\n"
        );
        call_tool(
            &client,
            &fixture.handle,
            &sid,
            id,
            "runvil_run",
            json!({"source":source,"roles":{"reviewer":binding},"wait_seconds":15}),
        )
    };
    let with_tools = r#"
local lookup = tools.adhoc({name="lookup", description="Look up a fact"}, function() return "ok" end)
tools.offer(lookup)
context:user("Review the draft")
return models.loop(models.get("reviewer"))"#;
    let mut jobs = Vec::new();
    for id in [2, 3] {
        let reply = run(id, with_tools, json!(MODEL)).await;
        let body = &reply["result"]["structuredContent"];
        assert_eq!(body["status"], "failed", "{reply}");
        let error = body["error_text"].as_str().expect("failure message");
        assert!(error.contains("rejected tools"), "{reply}");
        jobs.push(body["job_id"].as_str().expect("job id").to_owned());
        fixture.assert_quiet();
    }
    assert_ne!(jobs[0], jobs[1]);

    let text = "return models.infer(models.get('reviewer'), 'Review the draft')";
    let reply = run(4, text, json!(MODEL)).await;
    assert_eq!(
        reply["result"]["structuredContent"]["output"], "accepted",
        "{reply}"
    );
    assert!(
        fixture
            .only_call("/v1", KEY, "reviewer")
            .get("tools")
            .is_none()
    );

    let reply = run(5, with_tools, json!({"model":MODEL,"max_tokens":512})).await;
    assert_eq!(
        reply["result"]["structuredContent"]["output"], "accepted",
        "{reply}"
    );
    let sent = fixture.only_call("/v1", KEY, "reviewer");
    assert_eq!(sent["max_tokens"], 512);
    assert_eq!(sent["tools"].as_array().expect("tool offers").len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn gateway_reuses_rejections_across_endpoint_case_and_display_edits() {
    if !isolated("gateway_reuses_rejections_across_endpoint_case_and_display_edits") {
        return;
    }
    let home = TempDir::new().expect("temporary home");
    let fixture = Fixture::start(&home).await;
    fixture.probe("/v1", KEY).await;
    let alias = ModelId::new("LAB", "reviewer").expect("uppercase server");
    fixture.assert_rejected(tool_request(alias)).await;

    configure(&fixture.store, &fixture.mock, "Review Lab", "/v1", KEY);
    let model = ModelId::new("lab", "reviewer").expect("model");
    fixture.assert_rejected(tool_request(model)).await;
    assert_eq!(fixture.probe_report().await["cached"], true);
    fixture.assert_quiet();
    fixture.stop().await;
}

#[tokio::test]
async fn daemon_reload_clears_confirmed_tool_checks() {
    if !isolated("daemon_reload_clears_confirmed_tool_checks") {
        return;
    }
    let home = TempDir::new().expect("temporary home");
    let fixture = Fixture::start(&home).await;
    fixture.probe("/v1", KEY).await;
    assert_eq!(fixture.probe_report().await["cached"], true);
    fixture.assert_quiet();

    let url = format!(
        "{}{}",
        fixture.handle.base_url(),
        agent_service::ROUTE_RELOAD
    );
    let response = loopback_client()
        .post(url)
        .bearer_auth(fixture.handle.daemon_token())
        .send()
        .await
        .expect("reload daemon");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    fixture.assert_quiet();
    fixture.probe("/v1", KEY).await;
    fixture.stop().await;
}

#[tokio::test]
async fn gateway_rejects_prior_tool_history_without_new_offers() {
    if !isolated("gateway_rejects_prior_tool_history_without_new_offers") {
        return;
    }
    let home = TempDir::new().expect("temporary home");
    let fixture = Fixture::start(&home).await;
    fixture.probe("/v1", KEY).await;
    let call = ToolCall::from_parts("a", "lookup", json!({})).expect("tool call");
    let continued = InferenceRequest::new(
        ModelId::new("lab", "reviewer").expect("model"),
        vec![
            SharedItem::user("Review the draft"),
            SharedItem::new(MessageRole::Assistant, vec![MessageBlock::tool_call(call)]),
            SharedItem::tool("a", "done"),
        ],
        Vec::new(),
        InferenceOptions::default(),
    )
    .expect("completed tool exchange");
    fixture.assert_rejected(continued).await;
    fixture.stop().await;
}

#[tokio::test]
async fn gateway_rejection_is_scoped_to_the_live_key_and_endpoint() {
    if !isolated("gateway_rejection_is_scoped_to_the_live_key_and_endpoint") {
        return;
    }
    let home = TempDir::new().expect("temporary home");
    let fixture = Fixture::start(&home).await;
    let broker = GatewayBroker::new(
        GatewayConfig::from_url(&fixture.handle.base_url())
            .expect("gateway URL")
            .with_token(SecretString::new(fixture.handle.daemon_token()).expect("token")),
    )
    .expect("gateway broker");
    let model = ModelId::new("lab", "reviewer").expect("model");
    let request = tool_request(model.clone());

    // Change just one property of the rejected route at a time, on the same Host.
    for (path, key) in [("/v1", KEY), ("/v1", ROTATED), ("/other/v1", ROTATED)] {
        if key == ROTATED {
            configure(&fixture.store, &fixture.mock, "Lab", path, key);
            let reply = broker
                .infer(request.clone(), None)
                .await
                .expect("new route");
            assert_eq!(reply.visible_text(), "accepted");
            let sent = fixture.only_call(path, key, "reviewer");
            assert_eq!(sent["tools"][0]["function"]["name"], "lookup");
        }
        fixture.probe(path, key).await;
        let error = broker
            .infer(request.clone(), None)
            .await
            .expect_err("matching tool request must be refused locally");
        assert_eq!(
            error.facts.get(&ErrorFact::Reason),
            Some(&json!("unsupported_setting"))
        );
        assert!(error.message.contains("rejected tools"), "{error}");
        fixture.assert_quiet();
    }

    let distinct = ModelId::new("lab", "Reviewer").expect("case-sensitive model");
    let reply = broker
        .infer(tool_request(distinct), None)
        .await
        .expect("different model");
    assert_eq!(reply.visible_text(), "accepted");
    let sent = fixture.only_call("/other/v1", ROTATED, "Reviewer");
    assert_eq!(sent["tools"][0]["function"]["name"], "lookup");

    let reply = broker
        .infer(InferenceRequest::prompt(model, "Review the draft"), None)
        .await
        .expect("text request");
    assert_eq!(reply.visible_text(), "accepted");
    assert!(
        fixture
            .only_call("/other/v1", ROTATED, "reviewer")
            .get("tools")
            .is_none()
    );
    fixture.stop().await;
}
