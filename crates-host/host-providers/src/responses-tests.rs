use crate::{
    BaseUrl, Dialect, Endpoint, NativeStream, ProviderSpec, apply_profile, decode_reply,
    provider_by_name,
};
use runvil_context::{InferenceRequest, SharedItem};
use runvil_types::{
    ErrorCode, ErrorFact, InferenceOptions, InferenceStopReason, ModelDescriptor, ModelId,
    StreamEvent, ThinkingRequest, ThinkingSupport, ToolOffer, ToolReply,
};
use serde_json::{Value, json};
use std::sync::Arc;

fn route(id: &str, url: &str) -> Endpoint {
    let spec = ProviderSpec {
        dialect: Dialect::OpenAiResponses,
        ..(*provider_by_name("openai").unwrap()).clone()
    };
    Endpoint::new(id, Arc::new(spec), BaseUrl::new(url).unwrap(), None).unwrap()
}
fn encode(
    ep: &Endpoint,
    name: &str,
    msgs: Vec<SharedItem>,
    options: InferenceOptions,
) -> Result<Value, runvil_types::Error> {
    let id = ModelId::new(ep.id(), name).unwrap();
    let mut info = ModelDescriptor::new(id.clone(), "", None, None);
    apply_profile("openai", ep.dialect(), &mut info);
    let tools = vec![ToolOffer {
        name: "read".into(),
        description: "read".into(),
        input_schema: json!({"type":"object","properties":{"n":{"type":"integer"}}}),
    }];
    ep.encode_request(&info, InferenceRequest::new(id, msgs, tools, options)?)
}

fn body() -> Value {
    json!({"status":"completed","error":null,"output":[
        {"type":"reasoning","id":"rs","encrypted_content":"PRIVATE","summary":[]},
        {"type":"function_call","id":"fc1","call_id":"a","name":"read","arguments":"{ \"n\": 1 }","status":"completed"},
        {"type":"function_call","id":"fc2","call_id":"b","name":"read","arguments":"{}","status":"completed"},
        {"type":"message","id":"msg","role":"assistant","phase":"commentary","status":"completed","content":[
            {"type":"output_text","text":"hé","annotations":[]},{"type":"output_text","text":"llo","annotations":[]}]}
        ],"usage":{"input_tokens":12,"output_tokens":7,"total_tokens":19,"input_tokens_details":{"cached_tokens":3},"output_tokens_details":{"reasoning_tokens":4}}})
}

#[test]
fn citations_and_partial_message_status_survive_replay() {
    let ep = route("lab", "https://example.test");
    let mut data = body();
    data["status"] = json!("incomplete");
    data["incomplete_details"] = json!({"reason":"max_output_tokens"});
    data["output"] = json!([body()["output"][3]]);
    data["output"][0]["status"] = json!("incomplete");
    data["output"][0]["content"][1]["annotations"] = json!([{
        "type":"url_citation","url":"https://example.test/source","title":"Source","start_index":0,"end_index":2
    }]);
    let reply = ep.decode_reply("m", &data).unwrap();
    let wire = encode(
        &ep,
        "m",
        reply.output().to_vec(),
        InferenceOptions::default(),
    )
    .unwrap();
    assert_eq!(wire["input"], data["output"]);
}

#[test]
fn ordered_round_trip_and_endpoint_ownership() {
    let ep = route("lab", "https://example.test");
    let data = body();
    let reply = ep.decode_reply("m", &data).unwrap();
    assert_eq!(reply.stop_reason(), &InferenceStopReason::ToolCalls);
    assert_eq!(reply.visible_text(), "héllo");
    assert_eq!(reply.output().len(), 4);
    assert_eq!(reply.usage().unwrap().reasoning_tokens, Some(4));
    assert_eq!(reply.usage().unwrap().cached_tokens, Some(3));
    let calls = reply.pending_calls();
    let results = vec![
        ToolReply::error(calls[1], "failed"),
        ToolReply::text(calls[0], "ok"),
    ];
    let mut msgs = vec![SharedItem::system("sys"), SharedItem::user("question")];
    msgs.extend(reply.exchange(results.clone()).unwrap());
    let restored: Vec<SharedItem> =
        serde_json::from_value(serde_json::to_value(&msgs).unwrap()).unwrap();
    let send =
        |e: &Endpoint, m: &str, v: Vec<SharedItem>| encode(e, m, v, InferenceOptions::default());
    let wire = send(&ep, "gpt-5.4-mini", restored.clone()).unwrap();
    assert_eq!(
        wire["input"],
        json!([
            {"role":"system","content":[{"type":"input_text","text":"sys"}]},
            {"role":"user","content":[{"type":"input_text","text":"question"}]},
            data["output"][0],data["output"][1],data["output"][2],data["output"][3],
            {"type":"function_call_output","call_id":"a","output":"ok"},
            {"type":"function_call_output","call_id":"b","output":"{\"error\":\"failed\"}"}
        ])
    );
    assert_eq!(wire["tools"][0]["strict"], false);
    assert_eq!(wire["tools"][0]["name"], "read");
    assert!(send(&ep, "gpt-5.5", msgs.clone()).is_ok());
    assert!(send(&route("other", "https://example.test"), "m", msgs.clone()).is_err());
    let other = route("lab", "https://other.test");
    assert!(send(&other, "m", msgs.clone()).is_err());
    let mut mixed = msgs;
    mixed[2] = other.decode_reply("m", &data).unwrap().output()[0].clone();
    assert!(send(&ep, "m", mixed).is_err());
    let detached = decode_reply(ep.dialect(), "m", &data).unwrap();
    assert!(send(&ep, "m", detached.exchange(results).unwrap()).is_err());
    assert!(
        crate::encode_request(Dialect::OpenAi, &crate::test_support::request(restored)).is_err()
    );
}

#[test]
fn terminal_model_takes_precedence_over_the_creation_event() {
    let ep = route("lab", "https://example.test");
    let mut data = body();
    let plain = ep.decode_reply("requested", &data).unwrap();
    assert_eq!(plain.reported_model, None);
    for (terminal, expected) in [(Some("served"), "served"), (None, "initial")] {
        if let Some(name) = terminal {
            data["model"] = json!(name);
        } else {
            data["model"] = json!(" ");
        }
        let buffered = ep.decode_reply("requested", &data).unwrap();
        assert_eq!(buffered.model(), "requested");
        assert_eq!(buffered.reported_model.as_deref(), terminal);
        assert_eq!(buffered.output(), plain.output());

        let wire = crate::test_support::frames(&[
            json!({"type":"response.created","response":{"model":"initial"}}),
            json!({"type":"response.completed","response":data}),
        ]);
        let mut stream = NativeStream::for_endpoint(&ep, "requested").unwrap();
        stream.push(wire.as_bytes()).unwrap();
        let reply = stream.finish().unwrap();
        assert_eq!(reply.model(), "requested");
        assert_eq!(reply.reported_model.as_deref(), Some(expected));
        assert_eq!(reply.output(), plain.output());
    }
}

#[test]
fn split_utf8_and_interleaved_previews_use_terminal_output_once() {
    let ep = route("lab", "https://example.test");
    let wire = crate::test_support::frames(&[
        json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{"}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}),
        json!({"type":"response.output_text.delta","output_index":3,"content_index":1,"delta":"hé"}),
        json!({"type":"response.completed","response":body()}),
    ]);
    let mut stream = NativeStream::for_endpoint(&ep, "m").unwrap();
    let events: Vec<_> = wire
        .as_bytes()
        .chunks(1)
        .flat_map(|byte| stream.push(byte).unwrap())
        .collect();
    assert!(matches!(&events[0],StreamEvent::ArgumentDelta{at,..} if at.message==2));
    assert!(matches!(&events[1],StreamEvent::ArgumentDelta{at,..} if at.message==1));
    assert!(matches!(&events[2],StreamEvent::BlockDelta{at,..} if at.message==3 && at.block==1));
    assert!(!format!("{events:?}").contains("PRIVATE"));
    assert!(stream.finished());
    assert_eq!(
        stream.finish().unwrap().output(),
        ep.decode_reply("m", &body()).unwrap().output()
    );
}

#[test]
fn invalid_terminals_never_authorize_work() {
    let ep = route("lab", "https://example.test");
    for (path, bad) in [
        ("/status", json!("failed")),
        ("/status", json!("cancelled")),
        ("/error", json!(true)),
        ("/output/1/status", json!("in_progress")),
        ("/output/1/arguments", json!("[]")),
        ("/output/1/arguments", json!("{")),
        ("/output/2/call_id", json!("a")),
        ("/output/1/id", json!("fc2")),
        ("/output/0/type", json!("unknown")),
    ] {
        let mut data = body();
        *data.pointer_mut(path).unwrap() = bad;
        assert!(ep.decode_reply("m", &data).is_err(), "{path}");
    }
    for (wire_reason, expected) in [
        ("max_output_tokens", "length"),
        ("content_filter", "content_filter"),
    ] {
        let mut data = body();
        data["status"] = json!("incomplete");
        data["incomplete_details"] = json!({"reason": wire_reason});
        data["output"][2]["arguments"] = json!("{");
        let err = ep.decode_reply("m", &data).unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedResponse, "{wire_reason}");
        assert_eq!(err.facts[&ErrorFact::FinishReason], expected);
    }
    let mut malformed_call = body();
    malformed_call["output"][2]["arguments"] = json!("{");
    let err = ep.decode_reply("m", &malformed_call).unwrap_err();
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(err.facts.get(&ErrorFact::FinishReason), None);
    let mut data = body();
    data["status"] = json!("incomplete");
    data["incomplete_details"] = json!({"reason":"max_output_tokens"});
    data["output"] = json!([body()["output"][3]]);
    assert_eq!(
        ep.decode_reply("m", &data).unwrap().stop_reason(),
        &InferenceStopReason::Length
    );
    for items in [json!([]), json!([body()["output"][0]])] {
        data["output"] = items;
        for (status, reason) in [("completed", "stop"), ("incomplete", "length")] {
            data["status"] = json!(status);
            let err = ep.decode_reply("m", &data).unwrap_err();
            assert_eq!(err.code, ErrorCode::EmptyReply);
            assert_eq!(err.facts[&ErrorFact::FinishReason], reason);
            if data["output"].as_array().is_some_and(|a| !a.is_empty()) && reason == "length" {
                assert!(
                    err.message.contains("hit max_tokens during reasoning"),
                    "{err}"
                );
            }
        }
    }
    let mut stream = NativeStream::for_endpoint(&ep, "m").unwrap();
    let wire = crate::test_support::frames(&[
        json!({"type":"response.output_item.done","output_index":1,"item":body()["output"][1]}),
    ]);
    stream.push(wire.as_bytes()).unwrap();
    assert!(stream.finish().is_err());
}

#[test]
fn controls_distinguish_off_default_and_explicit_effort() {
    let ep = route("lab", "https://example.test");
    let send = |name, opts| encode(&ep, name, vec![SharedItem::user("hi")], opts);
    let opts = InferenceOptions::default();
    assert!(
        send("gpt-5.4", opts.clone())
            .unwrap()
            .get("reasoning")
            .is_none()
    );
    let off = opts.clone().with_thinking(ThinkingRequest::Disabled);
    assert_eq!(
        send("gpt-5.4", off.clone()).unwrap()["reasoning"]["effort"],
        "none"
    );
    let always_id = ModelId::new(ep.id(), "always-on-fixture").unwrap();
    let always_info = ModelDescriptor::new(always_id.clone(), "", None, ThinkingSupport::Always);
    let always_tools = vec![ToolOffer {
        name: "read".into(),
        description: "read".into(),
        input_schema: json!({"type":"object","properties":{"n":{"type":"integer"}}}),
    }];
    assert!(
        ep.encode_request(
            &always_info,
            InferenceRequest::new(
                always_id,
                vec![SharedItem::user("hi")],
                always_tools,
                off.clone()
            )
            .unwrap()
        )
        .is_err()
    );
    assert!(
        send("gpt-4.1-mini", off)
            .unwrap()
            .get("reasoning")
            .is_none()
    );
    assert_eq!(
        send(
            "gpt-5.4",
            opts.clone().with_thinking(ThinkingRequest::Enabled)
        )
        .unwrap()["reasoning"]["effort"],
        "medium"
    );
    assert_eq!(
        send("gpt-5.4", opts.clone().with_effort("highest")).unwrap()["reasoning"]["effort"],
        "xhigh"
    );
    assert!(send("unknown", opts.clone().with_effort("high")).is_err());
    assert!(
        send(
            "gpt-5.4",
            opts.with_thinking_budget(std::num::NonZeroU32::new(512).unwrap())
        )
        .is_err()
    );
}
