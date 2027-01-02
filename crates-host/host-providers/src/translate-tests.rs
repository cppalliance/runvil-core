use crate::Dialect::{Anthropic, Gemini, OpenAi};
use crate::test_support::{assistant, frames, request, signed_turn, stream};
use crate::{NativeStream, decode_reply, encode_request};
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, ErrorCode, ErrorFact, MessageBlock, ProviderReplayData, StreamBlockKind,
    StreamEvent, ToolReply,
};
use serde_json::json;

#[test]
fn native_model_metadata_is_optional_and_separate_from_the_requested_name() {
    for (dialect, field, mut body) in [
        (
            Anthropic,
            "model",
            json!({"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}),
        ),
        (
            Gemini,
            "modelVersion",
            json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}),
        ),
    ] {
        let plain = decode_reply(dialect, "requested", &body).unwrap();
        assert_eq!(plain.reported_model, None);
        for (value, expected) in [
            (json!("served"), Some("served")),
            (json!(" \t"), None),
            (json!(42), None),
        ] {
            body[field] = value;
            let reply = decode_reply(dialect, "requested", &body).unwrap();
            assert_eq!(reply.model(), "requested");
            assert_eq!(reply.reported_model.as_deref(), expected);
            assert_eq!(reply.output(), plain.output());
        }
    }
}

#[test]
fn native_streams_keep_the_model_from_earlier_frames() {
    let anthropic = frames(&[
        json!({"type":"message_start","message":{"model":"served"}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]);
    let gemini = frames(&[
        json!({"modelVersion":"served","candidates":[{"content":{"parts":[{"text":"ok"}]}}]}),
        json!({"modelVersion":" ","candidates":[{"finishReason":"STOP"}]}),
        json!({"usageMetadata":{"totalTokenCount":2}}),
    ]);
    for (dialect, wire) in [(Anthropic, anthropic), (Gemini, gemini)] {
        let mut decoder = NativeStream::new(dialect, "requested").unwrap();
        decoder.push(wire.as_bytes()).unwrap();
        let reply = decoder.finish().unwrap();
        assert_eq!(reply.model(), "requested");
        assert_eq!(reply.reported_model.as_deref(), Some("served"));
    }
}

#[test]
fn tool_reply_stream_kind_matches_the_completed_message_block() {
    let message = SharedItem::tool("call_1", "done");
    let mut turn = super::Turn::default();
    let mut events = Vec::new();
    let at = turn
        .start_block(Anthropic, (*message.blocks[0]).clone(), &mut events)
        .unwrap();
    assert_eq!(
        turn.blocks.as_slice(),
        std::slice::from_ref(message.blocks[0].as_ref())
    );
    assert_eq!(
        events,
        [StreamEvent::BlockStart {
            at,
            kind: StreamBlockKind::ToolReply,
        }]
    );
}

#[test]
fn nullable_provider_error_does_not_hide_success_or_failure() {
    let mut body =
        json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]});
    assert_eq!(
        decode_reply(Gemini, "m", &body).unwrap().visible_text(),
        "ok"
    );
    body["error"] = json!(null);
    assert_eq!(
        decode_reply(Gemini, "m", &body).unwrap().visible_text(),
        "ok"
    );
    body["error"] = json!("bad shape");
    assert_eq!(
        decode_reply(Gemini, "m", &body).unwrap_err().code,
        ErrorCode::MalformedResponse
    );
    body["error"] = json!({"code":429,"message":"slow down"});
    assert_eq!(
        decode_reply(Gemini, "m", &body).unwrap_err().code,
        ErrorCode::RateLimited
    );
}

#[test]
fn every_chunk_boundary_including_inside_utf8_and_last_frame_without_newline() {
    let wire = concat!(
        "event: message_start\r\ndata: {\"message\":{}}\r\n\r\n",
        "event:\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hé\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "data: {\"type\":\"message_stop\"}"
    );
    for cut in 0..=wire.len() {
        let mut decoder = stream(Anthropic);
        decoder.push(&wire.as_bytes()[..cut]).unwrap();
        decoder.push(&wire.as_bytes()[cut..]).unwrap();
        assert!(!decoder.finished());
        assert_eq!(decoder.finish().unwrap().visible_text(), "hé");
    }
    let mut decoder = stream(Gemini);
    decoder.push(br#"data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#).unwrap();
    assert_eq!(decoder.finish().unwrap().visible_text(), "ok");
}

#[test]
fn comments_and_keepalives_never_complete_a_stream_or_yield_previews() {
    assert!(NativeStream::new(OpenAi, "m").is_err());
    for dialect in [Anthropic, Gemini] {
        for end in ["", "data: [DONE]\n\n", "data: {broken\n\n", "data: {broken"] {
            let mut decoder = stream(dialect);
            assert!(
                decoder
                    .push(b": hello\n\nevent: ping\n\nid: 1\n\n")
                    .unwrap()
                    .is_empty()
            );
            assert!(!decoder.finished());
            if let Err(error) = decoder.push(end.as_bytes()) {
                assert_eq!(error.code, ErrorCode::MalformedResponse);
                assert!(decoder.finished());
            }
            assert_eq!(
                decoder.finish().unwrap_err().code,
                ErrorCode::MalformedResponse
            );
        }
    }
}

#[test]
fn an_empty_native_turn_preserves_the_finish_reason_for_the_tool_loop() {
    for (dialect, body, reason) in [
        (
            Anthropic,
            json!({"content":[], "stop_reason":"end_turn"}),
            "stop",
        ),
        (
            Gemini,
            json!({"candidates":[{"finishReason":"STOP"}]}),
            "stop",
        ),
        (
            Anthropic,
            json!({"content":[], "stop_reason":"max_tokens"}),
            "length",
        ),
    ] {
        let error = decode_reply(dialect, "model", &body).unwrap_err();
        assert_eq!(error.code, ErrorCode::EmptyReply);
        assert_eq!(error.facts[&ErrorFact::FinishReason], reason);
    }
}

#[test]
fn provider_errors_use_shared_classification_and_are_terminal() {
    for (dialect, error, expected) in [
        (
            Anthropic,
            json!({"type":"rate_limit_error","message":"slow"}),
            ErrorCode::RateLimited,
        ),
        (
            Anthropic,
            json!({"type":"authentication_error"}),
            ErrorCode::Unavailable,
        ),
        (
            Anthropic,
            json!({"type":"overloaded_error"}),
            ErrorCode::Overloaded,
        ),
        (
            Anthropic,
            json!({"type":"invalid_request_error"}),
            ErrorCode::Rejected,
        ),
        (
            Gemini,
            json!({"status":"RESOURCE_EXHAUSTED"}),
            ErrorCode::RateLimited,
        ),
        (
            Gemini,
            json!({"status":"PERMISSION_DENIED"}),
            ErrorCode::Unavailable,
        ),
        (
            Gemini,
            json!({"status":"INVALID_ARGUMENT"}),
            ErrorCode::Rejected,
        ),
        (
            Gemini,
            json!({"status":"RESOURCE_EXHAUSTED","code":500}),
            ErrorCode::ServerError,
        ),
        (
            Gemini,
            json!({"code":429,"message":"insufficient_quota"}),
            ErrorCode::QuotaExhausted,
        ),
    ] {
        let data = json!({"error":error});
        assert_eq!(
            decode_reply(dialect, "m", &data).unwrap_err().code,
            expected
        );
        let mut decoder = stream(dialect);
        let error = decoder.push(frames(&[data]).as_bytes()).unwrap_err();
        assert_eq!(error.code, expected);
        assert!(decoder.finished());
        assert_eq!(decoder.finish().unwrap_err(), error);
    }
}

#[test]
fn foreign_misplaced_oversized_and_unrecognized_replay_fails_before_dispatch() {
    let reply = signed_turn();
    let history = reply
        .exchange(vec![ToolReply::text(reply.pending_calls()[0], "ok")])
        .unwrap();
    for dialect in [Gemini, OpenAi] {
        assert!(encode_request(dialect, &request(history.clone())).is_err());
    }
    let signed = |signature: &str| ProviderReplayData {
        provider: "anthropic".into(),
        format: "thinking.v1".into(),
        payload: json!({"signature":signature}),
    };
    let item = SharedItem::assistant("x").with_replay(signed("s"));
    let huge = "a".repeat(crate::replay::MAX_REPLAY_BYTES);
    for bad in [
        item,
        assistant(vec![MessageBlock::text("x").with_replay(signed("s"))]),
        assistant(vec![MessageBlock::new(BlockContent::Opaque(
            ProviderReplayData {
                format: "future.v1".into(),
                ..signed("s")
            },
        ))]),
        assistant(vec![MessageBlock::new(BlockContent::Opaque(
            ProviderReplayData {
                format: "redacted_thinking.v1".into(),
                payload: json!({"type":"tool_use","data":"s"}),
                ..signed("s")
            },
        ))]),
        assistant(vec![
            MessageBlock::new(BlockContent::Reasoning {
                text: Some(String::new()),
            })
            .with_replay(signed(&huge)),
        ]),
    ] {
        assert_eq!(
            encode_request(Anthropic, &request(vec![bad]))
                .unwrap_err()
                .code,
            ErrorCode::InvalidValue
        );
    }
    let msg =
        json!({"content":[{"type":"redacted_thinking","data":huge}],"stop_reason":"end_turn"});
    assert_eq!(
        decode_reply(Anthropic, "m", &msg).unwrap_err().code,
        ErrorCode::MalformedResponse
    );
    let gemini = json!({"candidates":[{"content":{"parts":[{"text":"x","thoughtSignature":huge}]},"finishReason":"STOP"}]});
    assert_eq!(
        decode_reply(Gemini, "m", &gemini).unwrap_err().code,
        ErrorCode::MalformedResponse
    );
}

#[test]
fn both_encoders_reject_images_with_history_or_offers_before_writing() {
    use crate::{Endpoint, provider_by_name};
    use runvil_context::InferenceRequest;
    use runvil_types::{
        ImageSource, InferenceOptions, MessageRole, ModelDescriptor, ModelId, ToolCall, ToolOffer,
        ToolReplyPart,
    };
    use std::sync::Arc;

    let endpoint = Endpoint::from_provider(provider_by_name("openai").unwrap(), None).unwrap();
    let id = ModelId::new("openai", "review").unwrap();
    let mut info = ModelDescriptor::new(id.clone(), "Review", None, None);
    info.controls.tools_with_image_input = Some(false);
    let options = InferenceOptions::default();
    let tool = ToolOffer {
        name: "check".into(),
        description: "Check an image".into(),
        input_schema: json!({"type": "object", "properties": {}}),
    };
    let image = ImageSource {
        url: "data:image/png;base64,AA==".into(),
    };
    let picture = SharedItem::new(
        MessageRole::User,
        vec![MessageBlock::new(BlockContent::Image(image.clone()))],
    );
    let offers = std::slice::from_ref(&tool);
    endpoint
        .encode_parts(&info, &id, &[SharedItem::user("image")], offers, &options)
        .unwrap();
    endpoint
        .encode_parts(&info, &id, std::slice::from_ref(&picture), &[], &options)
        .unwrap();
    let call = ToolCall::from_parts("a", "check", json!({})).unwrap();
    let mut reply = ToolReply::text(&call, "image");
    reply.content.push(ToolReplyPart::Image(image));
    let assistant = SharedItem::new(MessageRole::Assistant, vec![MessageBlock::tool_call(call)]);
    let history = vec![
        picture.clone(),
        assistant.clone(),
        SharedItem::tool("a", "done"),
    ];
    let returned = vec![assistant, SharedItem::tool_reply(reply)];
    let shared = Arc::new(info.clone());
    for (messages, tools) in [
        (vec![picture.clone()], offers),
        (history, &[][..]),
        (returned, &[][..]),
    ] {
        let mut bytes = b"prefix".to_vec();
        let error = endpoint
            .encode_parts_into(&info, &id, &messages, tools, &options, &mut bytes)
            .unwrap_err();
        assert!(
            error.message.contains("call tools while reading images"),
            "{error}"
        );
        assert_eq!(bytes, b"prefix");
        let owned =
            InferenceRequest::new(id.clone(), messages, tools.to_vec(), options.clone()).unwrap();
        let owned_error = endpoint
            .encode_request_shared_into(&shared, owned, &mut bytes)
            .unwrap_err();
        assert_eq!(owned_error, error);
        assert_eq!(bytes, b"prefix");
    }
    info.input.image = Some(false);
    let error = endpoint
        .encode_parts(&info, &id, &[picture], &[], &options)
        .unwrap_err();
    assert!(error.message.contains("cannot read images"), "{error}");
}

#[test]
fn encode_parts_validates_history_and_tools_before_model_checks_and_matches_encode_request() {
    use crate::{Endpoint, provider_by_name};
    use runvil_context::InferenceRequest;
    use runvil_types::{InferenceOptions, ModelDescriptor, ModelId, ToolOffer};

    let endpoint = Endpoint::from_provider(provider_by_name("openai").unwrap(), None).unwrap();
    let id = ModelId::new("openai", "gpt-5.4-mini").unwrap();
    let info = ModelDescriptor::new(id.clone(), "GPT-5.4 mini", None, None);
    let mut bad_info = info.clone();
    bad_info.provider = Some("anthropic".into());
    let options = InferenceOptions::default();

    let ping = ToolOffer {
        name: "ping".into(),
        description: "Ping".into(),
        input_schema: json!({"type": "object", "properties": {}}),
    };
    let bad_schema = ToolOffer {
        name: "bad".into(),
        description: "Bad schema".into(),
        input_schema: json!("not-an-object"),
    };
    let orphan = vec![SharedItem::tool("orphan", "x")];
    let ok_messages = vec![SharedItem::user("go")];
    let dup_tools = [ping.clone(), ping.clone()];

    assert_eq!(
        endpoint
            .encode_parts(&info, &id, &orphan, &[], &options)
            .unwrap_err()
            .code,
        ErrorCode::InvalidValue
    );
    assert_eq!(
        endpoint
            .encode_parts(&info, &id, &ok_messages, &dup_tools, &options)
            .unwrap_err()
            .code,
        ErrorCode::ToolSchemaInvalid
    );
    assert_eq!(
        endpoint
            .encode_parts(&info, &id, &ok_messages, &[bad_schema], &options)
            .unwrap_err()
            .code,
        ErrorCode::ToolSchemaInvalid
    );

    // History runs before tools, and both run before deployment validation.
    assert_eq!(
        endpoint
            .encode_parts(&bad_info, &id, &orphan, &dup_tools, &options)
            .unwrap_err()
            .code,
        ErrorCode::InvalidValue
    );
    assert_eq!(
        endpoint
            .encode_parts(&bad_info, &id, &ok_messages, &dup_tools, &options)
            .unwrap_err()
            .code,
        ErrorCode::ToolSchemaInvalid
    );

    let owned = InferenceRequest::new(
        id.clone(),
        ok_messages.clone(),
        vec![ping.clone()],
        options.clone(),
    )
    .unwrap();
    let from_owned = endpoint.encode_request(&info, owned).unwrap();
    let from_parts = endpoint
        .encode_parts(&info, &id, &ok_messages, &[ping], &options)
        .unwrap();
    assert_eq!(from_parts, from_owned);
}

#[test]
fn both_encoders_check_profile_then_identity_then_settings_before_chat() {
    use crate::{Endpoint, provider_by_name};
    use runvil_context::InferenceRequest;
    use runvil_types::{InferenceOptions, ModelDescriptor, ModelId};
    use std::num::NonZeroU32;

    let endpoint = Endpoint::from_provider(provider_by_name("openai").unwrap(), None).unwrap();
    let id = ModelId::new("openai", "review").unwrap();
    let other = ModelId::new("openai", "different").unwrap();
    let mut info = ModelDescriptor::new(id.clone(), "Review", None, None);
    info.output.text = Some(false);
    info.max_output = NonZeroU32::new(64);
    let excessive = InferenceOptions::default().with_max_tokens(NonZeroU32::new(65).unwrap());
    let check =
        |info: &ModelDescriptor, model: &ModelId, options: &InferenceOptions, reason: &str| {
            let request =
                InferenceRequest::prompt(model.clone(), "go").with_options(options.clone());
            let mut bytes = b"prefix".to_vec();
            let error = endpoint
                .encode_parts_into(info, model, request.messages(), &[], options, &mut bytes)
                .unwrap_err();
            assert_eq!(error.facts[&ErrorFact::Reason], reason);
            assert_eq!(bytes, b"prefix");
            assert_eq!(endpoint.encode_request(info, request).unwrap_err(), error);
        };
    info.provider = Some("anthropic".into());
    check(&info, &other, &excessive, "provider_config");
    info.provider = None;
    check(&info, &other, &excessive, "requirement_conflict");
    check(&info, &id, &excessive, "invalid_value");
    check(
        &info,
        &id,
        &InferenceOptions::default(),
        "unsupported_setting",
    );
}

#[test]
fn synthetic_in_stream_auth_errors_do_not_report_http_rejection_status() {
    let gemini = json!({"error": {"status": "PERMISSION_DENIED", "message": "denied"}});
    let gemini_err = decode_reply(Gemini, "m", &gemini).unwrap_err();
    assert_eq!(gemini_err.code, ErrorCode::Unavailable);
    assert_eq!(gemini_err.provider_rejection_status(), None);
    assert!(!gemini_err.facts.contains_key(&ErrorFact::HttpStatus));

    let anthropic = json!({"error": {"type": "authentication_error", "message": "bad key"}});
    let anthropic_err = decode_reply(Anthropic, "m", &anthropic).unwrap_err();
    assert_eq!(anthropic_err.code, ErrorCode::Unavailable);
    assert_eq!(anthropic_err.provider_rejection_status(), None);
    assert!(!anthropic_err.facts.contains_key(&ErrorFact::HttpStatus));
}
