//! The request a round sends, from messages, tools, and options that a real
//! Engine run produced: the OpenAI function-call shape of a replayed tool
//! turn, message order, tool wrapping, and the option fields. Each test
//! sends the request through `DirectClient` to a loopback OpenAI-compatible
//! endpoint and reads back the body it received.

#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_engine::effect::{Effect, EffectAnswer, IssuedEffect, ModelQuery, ModelQueryAnswer};
use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step, ToolCatalog};
use runvil_types::{
    InferenceOptions, MessageBlock, MessageRole, ModelDescriptor, ModelId, ModelRole,
    ModelWorkload, SamplingTemperature, SecretString, ThinkingSupport, Timestamp, ToolCall,
    ToolDescriptor, ToolId, ToolOutput,
};
use serde_json::{Value, json};

use runvil_host::client::{Dialect, Model};

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

fn openai_body(model: &str, pieces: &[&str]) -> String {
    let mut body = String::new();
    for text in pieces {
        let event = json!({
            "model": model,
            "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
        });
        writeln!(body, "data: {event}\n").unwrap();
    }
    let stop = json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    write!(body, "data: {stop}\n\ndata: [DONE]\n\n").unwrap();
    body
}

fn model_id() -> ModelId {
    ModelId::new("local", "analyst").expect("a valid direct model id")
}

fn deployment() -> ModelDescriptor {
    ModelDescriptor::new(
        model_id(),
        "Plays the model from a script",
        NonZeroU32::new(8_192),
        ThinkingSupport::Never,
    )
    .with_provider("local")
    .with_kind(ModelWorkload::Chat)
}

/// One tool a round offers: its name, description, and parameters schema.
type Offered = (&'static str, &'static str, Value);

/// Drives a facade `Run` through one tool round and returns what its second
/// `Chat` effect sent.
///
/// The section offers every tool in `offered` as `example/test/<name>`, so
/// the model sees it as `example_test_<name>`, and runs `models.loop` over
/// one user message. The section's render is answered with its tools
/// unchanged; the first `Chat` effect with a call to the first tool,
/// `call_1` with `{"value":"one"}`; the tool call with the trusted output
/// `echoed: one`; and the second `Chat` effect, recorded here, with the
/// text `done`.
fn tool_round(offered: &[Offered]) -> InferenceRequest {
    let mut offers = String::new();
    for (name, _, _) in offered {
        writeln!(offers, "tools.offer('example/test/{name}')").expect("a String takes every write");
    }
    let source = format!(
        "---\nname: round\ndescription: One tool round.\nrunvil: 0\n\
         ---\n\n## Ask\n\n\
         ```lua\n{offers}context:user('echo once')\n\
         return models.loop()\n```\n"
    );
    let first_wire_name = format!("example_test_{}", offered[0].0);
    let parsed = Prompt::parse(&|_: &str| Ok(source.clone()), "prompt");
    let prompt = parsed.expect("the round prompt parses");
    let tools: Vec<ToolDescriptor> = offered
        .iter()
        .map(|(name, description, parameters)| {
            ToolId::parse(&format!("example/test/{name}"))
                .expect("a valid tool id")
                .into_tool_info(*description, parameters.clone())
        })
        .collect();
    let model = deployment();
    let ctx = RunParams::new(RunSeed::from_bytes([7; 32]), Timestamp::UNIX_EPOCH);
    let catalog = ToolCatalog::new(tools).expect("the offered tools are distinct");
    let ctx = ctx
        .with_tools(catalog)
        .with_models(BTreeMap::from([(ModelRole::Default, model.clone())]));
    let mut run = Run::new(Arc::new(prompt), "{}", ctx);
    let mut rounds = Vec::new();
    let result = loop {
        let effects = match run.step() {
            Step::Pending { effects, .. } => effects,
            Step::Done { result, .. } => break result,
        };
        for IssuedEffect { id, effect, .. } in effects {
            let answer = match effect {
                Effect::Chat {
                    binding,
                    messages,
                    tools,
                    ..
                } => {
                    let reply = if rounds.is_empty() {
                        let call = ToolCall::from_parts(
                            "call_1",
                            first_wire_name.as_str(),
                            json!({ "value": "one" }),
                        )
                        .expect("a whole call");
                        InferenceResponse::tool_calls(binding.id().name(), vec![call])
                    } else {
                        InferenceResponse::text(binding.id().name(), "done")
                    };
                    rounds.push(
                        InferenceRequest::from_binding(&binding, messages, &tools)
                            .expect("the Engine produced a valid round"),
                    );
                    EffectAnswer::Chat(
                        reply.map(|response| (Box::new(response), Box::new(binding.render_info()))),
                    )
                }
                Effect::Render { offered, .. } => EffectAnswer::Render(offered),
                Effect::ToolCall { .. } => {
                    EffectAnswer::ToolCall(Ok(ToolOutput::trusted("echoed: one")))
                }
                Effect::Models(query) => EffectAnswer::Models(match query {
                    ModelQuery::List { .. } => ModelQueryAnswer::List(vec![model.clone()]),
                    ModelQuery::Resolve { .. } => {
                        ModelQueryAnswer::Resolved(Some(Box::new(model.clone())))
                    }
                }),
                _ => EffectAnswer::Dropped,
            };
            run.resume(id, answer);
        }
    };
    assert_eq!(
        result,
        Ok("done".to_owned()),
        "the round runs to its terminal reply"
    );
    assert_eq!(rounds.len(), 2, "one tool round, then the terminal round");
    rounds.pop().expect("the terminal round was recorded")
}

/// The `echo` tool with a one-string-field schema.
fn echo() -> Offered {
    (
        "echo",
        "Echo a value.",
        json!({
            "type": "object",
            "properties": { "value": { "type": "string" } },
            "required": ["value"],
        }),
    )
}

/// Records the OpenAI request and answers it with a one-chunk reply.
fn recording_app(sent: Arc<Mutex<Option<Value>>>) -> axum::Router {
    use axum::Router;
    use axum::routing::post;

    Router::new().route(
        "/v1/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let sent = Arc::clone(&sent);
            async move {
                let reply = openai_body(body["model"].as_str().unwrap(), &["ok"]);
                *sent.lock().unwrap() = Some(body);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    reply,
                )
            }
        }),
    )
}

/// Returns the JSON body the direct endpoint received.
async fn body_sent(request: InferenceRequest) -> Value {
    let sent = Arc::new(Mutex::new(None));
    let root = serve(recording_app(Arc::clone(&sent))).await;
    let client = Model::with_endpoint(
        request.model().server(),
        Dialect::OpenAi,
        &root,
        request.model().name(),
        SecretString::new("tok").unwrap(),
    )
    .expect("a loopback OpenAI endpoint")
    .with_model_info(deployment())
    .expect("same profile used by the Engine");
    InferenceBroker::infer(&client, request, None)
        .await
        .expect("the mock round completes");
    sent.lock()
        .unwrap()
        .take()
        .expect("the direct endpoint received the request")
}

/// Checks every `messages[].tool_calls[]` entry against the OpenAI
/// function-call schema a strict endpoint enforces, returning the
/// offending path for the first violation.
fn check_openai_tool_calls(body: &Value) -> Result<(), String> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "request body had no messages array".to_owned())?;
    for (message_index, message) in messages.iter().enumerate() {
        let Some(calls) = message.get("tool_calls").filter(|calls| !calls.is_null()) else {
            continue;
        };
        let calls = calls.as_array().ok_or_else(|| {
            format!("messages[{message_index}].tool_calls was present but not an array")
        })?;
        for (call_index, call) in calls.iter().enumerate() {
            let path = format!("messages[{message_index}].tool_calls[{call_index}]");
            if !call.is_object() {
                return Err(format!("{path} was not an object"));
            }
            if call.get("type") != Some(&Value::String("function".to_owned())) {
                return Err(format!("{path}.type must be the string \"function\""));
            }
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path} had no string id"))?;
            if id.trim().is_empty() {
                return Err(format!("{path}.id was blank"));
            }
            let function = call
                .get("function")
                .filter(|function| function.is_object())
                .ok_or_else(|| format!("{path}.function was not an object"))?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.function had no string name"))?;
            if name.trim().is_empty() {
                return Err(format!("{path}.function.name was blank"));
            }
            let raw = function
                .get("arguments")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    format!("{path}.function.arguments was not a JSON-encoded string")
                })?;
            let decoded = serde_json::from_str::<Value>(raw).map_err(|error| {
                format!("{path}.function.arguments was not valid JSON: {error}")
            })?;
            if !decoded.is_object() {
                return Err(format!(
                    "{path}.function.arguments did not decode to a JSON object"
                ));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_replayed_tool_call_turn_serializes_in_the_openai_function_shape() {
    let round = tool_round(&[echo()]);
    let request = InferenceRequest::new(
        round.model().clone(),
        round.messages().to_vec(),
        Vec::new(),
        round.options().clone(),
    )
    .unwrap();
    let body = body_sent(request).await;
    assert_eq!(check_openai_tool_calls(&body), Ok(()), "{body}");
    let call = &body["messages"][1]["tool_calls"][0];
    assert_eq!(call["id"], "call_1");
    assert_eq!(call["type"], "function");
    assert_eq!(call["function"]["name"], "example_test_echo");
    assert_eq!(call["function"]["arguments"], "{\"value\":\"one\"}");
    assert_eq!(body["messages"][2]["role"], "tool");
    assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
    assert_eq!(body["messages"][2]["content"], "echoed: one");
}

#[tokio::test]
async fn messages_go_out_verbatim_in_order() {
    let call = ToolCall::from_parts("call_1", "echo", json!({"value":"one"})).unwrap();
    let messages = vec![
        SharedItem::user("draft text"),
        SharedItem::new(
            MessageRole::Assistant,
            vec![MessageBlock::text("done"), MessageBlock::tool_call(call)],
        ),
        SharedItem::tool("call_1", "echoed: one"),
    ];
    let request = InferenceRequest::new(
        model_id(),
        messages,
        Vec::new(),
        InferenceOptions::default(),
    )
    .unwrap();
    let body = body_sent(request).await;
    assert_eq!(
        body["messages"],
        json!([
            { "role": "user", "content": "draft text" },
            { "role": "assistant", "content": "done", "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": { "name": "echo", "arguments": "{\"value\":\"one\"}" }
            }] },
            { "role": "tool", "content": "echoed: one", "tool_call_id": "call_1" },
        ])
    );
}

#[tokio::test]
async fn each_tool_is_wrapped_as_a_function_with_its_schema_in_order() {
    let (_, _, parameters) = echo();
    let round = tool_round(&[
        echo(),
        ("grab", "Grab a value", json!({ "type": "object" })),
    ]);
    let body = body_sent(round).await;
    assert_eq!(
        body["tools"],
        json!([
            {
                "type": "function",
                "function": {
                    "name": "example_test_echo",
                    "description": "Echo a value.",
                    "parameters": parameters,
                },
            },
            {
                "type": "function",
                "function": {
                    "name": "example_test_grab",
                    "description": "Grab a value",
                    "parameters": { "type": "object" },
                },
            },
        ])
    );
}

#[tokio::test]
async fn unset_options_send_no_option_fields() {
    let body = body_sent(InferenceRequest::prompt(model_id(), "hi")).await;
    assert_eq!(body["model"], "analyst");
    for field in ["temperature", "max_tokens", "chat_template_kwargs"] {
        assert!(body.get(field).is_none(), "{field} is absent: {body}");
    }
}

#[tokio::test]
async fn the_body_always_streams_and_asks_for_usage() {
    let body = body_sent(InferenceRequest::prompt(model_id(), "hi")).await;
    assert_eq!(body["model"], "analyst");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert!(body.get("tools").is_none(), "no tools field without tools");
    assert!(body.get("temperature").is_none());
}

#[tokio::test]
async fn options_and_tools_reach_the_body() {
    let options = InferenceOptions {
        temperature: Some(SamplingTemperature::new(0.0).expect("0.0 is valid")),
        max_tokens: NonZeroU32::new(128),
        ..InferenceOptions::default()
    };
    let round = tool_round(&[("echo", "Echo.", json!({ "type": "object" }))]);
    let body = body_sent(round.with_options(options)).await;
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], 128);
    assert!(body.get("chat_template_kwargs").is_none());
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "example_test_echo");
}

#[tokio::test]
async fn an_empty_tool_list_sends_no_tools_field() {
    let body = body_sent(InferenceRequest::prompt(model_id(), "hi")).await;
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
}
