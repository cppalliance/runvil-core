use super::address;
use crate::test_support::request;
use crate::{Dialect::Gemini, encode_request};
use runvil_types::{
    InferenceOptions, InferenceRequest, Message, Temperature, Thinking, ToolDefinition,
};
use serde_json::json;
use std::num::NonZeroU32;

#[test]
fn generation_settings_and_streaming_url_are_independent() {
    for (mode, config) in [
        (Thinking::Enabled, json!({"includeThoughts":true})),
        (Thinking::Disabled, json!({"thinkingBudget":0})),
        (
            Thinking::Adaptive,
            json!({"includeThoughts":true,"thinkingBudget":-1}),
        ),
    ] {
        let req = request(vec![Message::user("hi")]).with_options(InferenceOptions {
            temperature: Some(Temperature::new(0.5).unwrap()),
            max_tokens: NonZeroU32::new(20),
            thinking: Some(mode),
        });
        assert_eq!(
            encode_request(Gemini, &req).unwrap(),
            json!({
                "contents":[{"role":"user","parts":[{"text":"hi"}]}],
                "generationConfig":{"temperature":0.5,"maxOutputTokens":20,"thinkingConfig":config}
            })
        );
    }
}

#[test]
fn function_schemas_strip_keywords_but_keep_literal_data_and_property_names() {
    let literal = json!({"strict":true,"$id":"data","$defs":{"key":1}});
    let schema = json!({
        "$schema":"draft","$id":"root","$defs":{},"strict":true,"type":"object","additionalProperties":false,
        "properties":{
            "strict":{"type":"boolean","$id":"inner"},
            "$id":{"type":"string"},
            "list":{"items":[{"$schema":"x","type":"object"}]},
            "choice":{"const":literal,"examples":[literal],"enum":[literal],"default":literal}
        },
        "definitions":{"strict":{"$schema":"draft","type":"object"},"$id":{"type":"string","strict":true}}
    });
    let req = InferenceRequest::new(
        request(vec![]).model().clone(),
        vec![],
        vec![
            ToolDefinition {
                name: "find".into(),
                description: "Finds.".into(),
                input_schema: schema,
            },
            ToolDefinition {
                name: "finish".into(),
                description: String::new(),
                input_schema: json!({"type":"object"}),
            },
        ],
        InferenceOptions::default(),
    )
    .unwrap();
    assert_eq!(
        encode_request(Gemini, &req).unwrap()["tools"],
        json!([{"functionDeclarations":[
            {"name":"find","description":"Finds.","parametersJsonSchema":{
                "type":"object","additionalProperties":false,
                "properties":{"strict":{"type":"boolean"},"$id":{"type":"string"},"list":{"items":[{"type":"object"}]},
                "choice":{"const":literal,"examples":[literal],"enum":[literal],"default":literal}},
                "definitions":{"strict":{"type":"object"},"$id":{"type":"string"}}
            }},
            {"name":"finish","description":"","parametersJsonSchema":{"type":"object"}}
        ]}])
    );
}

#[test]
fn s16_18_the_address_names_the_model_and_the_method() {
    let base = "https://generativelanguage.googleapis.com/v1beta";
    assert_eq!(
        address(base, "gemini-2.5-flash", false).as_deref(),
        Ok(format!("{base}/models/gemini-2.5-flash:generateContent").as_str())
    );
    assert_eq!(
        address(base, "gemini-2.5-flash", true).as_deref(),
        Ok(format!("{base}/models/gemini-2.5-flash:streamGenerateContent?alt=sse").as_str())
    );
    // Decision G1: what an address can't carry in its path is encoded, so a
    // name never changes the query; `/` is kept.
    assert_eq!(
        address(base, "tuned/a b?x=1#y%", false).as_deref(),
        Ok(format!("{base}/models/tuned/a%20b%3Fx%3D1%23y%25:generateContent").as_str())
    );
    assert!(address(base, "tuned/a.b/..c", false).is_ok());
    assert_eq!(
        address("http://127.0.0.1:9", "m", false).as_deref(),
        Ok("http://127.0.0.1:9/models/m:generateContent")
    );
}

/// A name whose dot segments would leave `<base_url>/models/` gives no
/// address, so nothing (and no key) is sent.
#[test]
fn s16_18_a_name_that_would_leave_the_models_place_gives_no_address() {
    let base = "https://generativelanguage.googleapis.com/v1beta";
    for name in [
        "../../admin",
        "./x/../..",
        "%2e%2e/admin",
        "%2E%2E/admin",
        "a/%2e",
        ".",
        "..",
        ".%2e/admin",
        "%2e./admin",
        "tuned/..",
        "..\\admin",
        "x\\..\\..",
        "..%5Cadmin",
    ] {
        assert!(address(base, name, false).is_err(), "{name}");
        assert!(address(base, name, true).is_err(), "{name}");
    }
}
