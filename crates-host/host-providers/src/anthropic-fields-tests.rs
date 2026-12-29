use crate::test_support::request;
use crate::{Dialect::Anthropic, encode_request};
use runvil_context::{InferenceRequest, SharedItem};
use runvil_types::{InferenceOptions, SamplingTemperature, ThinkingRequest, ToolOffer};
use serde_json::json;
use std::num::NonZeroU32;

#[test]
fn model_settings_and_tools_use_messages_fields() {
    let req = request(vec![SharedItem::user("hi")]);
    let plain = encode_request(Anthropic, &req).unwrap();
    assert_eq!(
        plain,
        json!({"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],"max_tokens":4096,"stream":true})
    );
    let schema = json!({"type":"object","properties":{"q":{"type":"string"}}});
    let req = InferenceRequest::new(
        req.model().clone(),
        req.messages().to_vec(),
        vec![ToolOffer {
            name: "find".into(),
            description: "Finds.".into(),
            input_schema: schema.clone(),
        }],
        InferenceOptions {
            temperature: Some(SamplingTemperature::new(0.25).unwrap()),
            max_tokens: NonZeroU32::new(500),
            thinking: Some(ThinkingRequest::Disabled),
            ..InferenceOptions::default()
        },
    )
    .unwrap();
    let encoded = encode_request(Anthropic, &req).unwrap();
    assert_eq!(encoded["temperature"], 0.25);
    assert_eq!(encoded["max_tokens"], 500);
    assert_eq!(encoded["thinking"], json!({"type":"disabled"}));
    assert_eq!(encoded["tool_choice"], json!({"type":"auto"}));
    assert_eq!(
        encoded["tools"],
        json!([{"name":"find","description":"Finds.","input_schema":schema}])
    );
}

#[test]
fn adaptive_and_budgeted_thinking_are_distinct() {
    let encode = |thinking, max| {
        encode_request(
            Anthropic,
            &request(vec![SharedItem::user("hi")]).with_options(InferenceOptions {
                thinking: Some(thinking),
                max_tokens: NonZeroU32::new(max),
                ..InferenceOptions::default()
            }),
        )
    };
    assert_eq!(
        encode(ThinkingRequest::Adaptive, 4096).unwrap()["thinking"],
        json!({"type":"adaptive"})
    );
    assert_eq!(
        encode(ThinkingRequest::Enabled, 4096).unwrap()["thinking"],
        json!({"type":"enabled","budget_tokens":1024})
    );
    assert!(encode(ThinkingRequest::Enabled, 1024).is_err());
}
