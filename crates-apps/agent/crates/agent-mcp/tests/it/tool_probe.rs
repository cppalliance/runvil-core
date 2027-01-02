//! A paid check and subsequent live requests share one daemon's evidence.

use std::io::Write as _;
use std::sync::mpsc;

use agent_auth::{CredentialStore, Dialect};
use agent_mcp::{ServeOptions, ServerHandle, start_server};
use runvil_context::{InferenceBroker as _, InferenceRequest, SharedItem};
use runvil_host::client::{GatewayBroker, GatewayConfig};
use runvil_types::{ErrorFact, InferenceOptions, ModelId, SecretString, ToolOffer};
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

fn configure(store: &CredentialStore, mock: &MockHttp, path: &str, key: &str) {
    store
        .upsert_custom_endpoint(
            "lab",
            "Lab",
            &format!("http://{}{path}", mock.addr),
            Dialect::OpenAi,
            Some(key),
        )
        .expect("configure local provider");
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
        configure(&store, &mock, "/v1", KEY);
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

    fn only_call(&self, path: &str, key: &str) -> Value {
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
        assert_eq!(request["model"], "reviewer");
        request
    }

    fn assert_quiet(&self) {
        assert!(matches!(
            self.calls.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    async fn probe(&self, path: &str, key: &str) {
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
        assert_eq!(report["cached"], false);
        let sent = self.only_call(path, key);
        assert_eq!(sent["tools"][0]["function"]["name"], "ping");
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
    assert!(fixture.only_call("/v1", KEY).get("tools").is_none());

    let reply = run(5, with_tools, json!({"model":MODEL,"max_tokens":512})).await;
    assert_eq!(
        reply["result"]["structuredContent"]["output"], "accepted",
        "{reply}"
    );
    let sent = fixture.only_call("/v1", KEY);
    assert_eq!(sent["max_tokens"], 512);
    assert_eq!(sent["tools"].as_array().expect("tool offers").len(), 1);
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
    let request = InferenceRequest::new(
        model.clone(),
        vec![SharedItem::user("Review the draft")],
        vec![ToolOffer {
            name: "lookup".into(),
            description: "Look up a fact".into(),
            input_schema: json!({"type":"object","properties":{}}),
        }],
        InferenceOptions::default(),
    )
    .expect("tool request");

    // Change just one property of the rejected route at a time, on the same Host.
    for (path, key) in [("/v1", KEY), ("/v1", ROTATED), ("/other/v1", ROTATED)] {
        if key == ROTATED {
            configure(&fixture.store, &fixture.mock, path, key);
            let reply = broker
                .infer(request.clone(), None)
                .await
                .expect("new route");
            assert_eq!(reply.visible_text(), "accepted");
            let sent = fixture.only_call(path, key);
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

    let reply = broker
        .infer(InferenceRequest::prompt(model, "Review the draft"), None)
        .await
        .expect("text request");
    assert_eq!(reply.visible_text(), "accepted");
    assert!(
        fixture
            .only_call("/other/v1", ROTATED)
            .get("tools")
            .is_none()
    );
    fixture.stop().await;
}
