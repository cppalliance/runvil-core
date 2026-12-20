//! S-16.18's other fields: generationConfig, tools, toolConfig, the
//! fields left out, and the address.

use super::address;
use super::request;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
/// The Gemini body for the chat `chat` (an object).
fn translated(chat: Value) -> Value {
    match chat {
        Value::Object(chat) => Value::Object(request(&chat)),
        other => panic!("not an object: {other}"),
    }
}

#[test]
fn s16_18_generation_config_takes_the_four_fields() {
    let body = translated(json!({
        "messages": [{"role": "user", "content": "hi"}],
        "temperature": 0.5,
        "top_p": 0.9,
        "max_tokens": 10,
        "max_completion_tokens": 20,
        "stop": "END",
    }));
    assert_eq!(
        body["generationConfig"],
        json!({"temperature": 0.5, "topP": 0.9, "maxOutputTokens": 20, "stopSequences": ["END"]})
    );
    let body = translated(json!({"max_tokens": 10, "stop": ["a", "b"], "top_p": null}));
    assert_eq!(
        body["generationConfig"],
        json!({"maxOutputTokens": 10, "stopSequences": ["a", "b"]})
    );
    let none = translated(json!({"messages": [], "temperature": null}));
    assert!(none.get("generationConfig").is_none(), "{none}");

    let off = translated(json!({
        "messages": [{"role": "user", "content": "hi"}],
        "chat_template_kwargs": {"enable_thinking": false},
    }));
    assert_eq!(
        off["generationConfig"],
        json!({"thinkingConfig": {"thinkingBudget": 0}})
    );

    let on = translated(json!({
        "messages": [{"role": "user", "content": "hi"}],
        "chat_template_kwargs": {"enable_thinking": true},
    }));
    assert_eq!(
        on["generationConfig"],
        json!({"thinkingConfig": {"includeThoughts": true}})
    );
}

#[test]
fn s16_18_model_stream_and_other_fields_are_left_out() {
    let body = translated(json!({
        "model": "public",
        "stream": true,
        "stream_options": {"include_usage": true},
        "seed": 1,
        "response_format": {"type": "json_object"},
        "user": "u",
        "messages": [{"role": "user", "content": "hi"}],
    }));
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["contents"]);
}

#[test]
fn s16_18_tools_become_function_declarations_with_the_cleaned_schema() {
    let body = translated(json!({
        "tools": [
            {"type": "function", "function": {
                "name": "find",
                "description": "Finds.",
                "strict": true,
                "parameters": {
                    "$schema": "x", "$id": "y", "type": "object",
                    "additionalProperties": false, "strict": true,
                    "$defs": {"a": {}},
                    "properties": {
                        "q": {"type": ["string", "null"], "default": "all"},
                        "strict": {"type": "boolean", "$schema": "inner"},
                        "$id": {"type": "string"},
                        "arguments": {"type": "object", "description": "Open object"},
                        "mode": {"oneOf": [{"const": "fast"}, {"const": "deep"}]},
                        "list": {"type": "array", "items": [
                            {"type": "object", "$id": "z", "properties": {}},
                        ]},
                    },
                },
            }},
            {"type": "function", "function": {
                "name": "finish",
                "description": "Zero-arg tool.",
                "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
            }},
            {"type": "function", "function": {"name": "bare", "parameters": "nope"}},
            {"type": "retrieval"},
        ],
    }));
    assert_eq!(
        body["tools"],
        json!([{"functionDeclarations": [
            {"name": "find", "description": "Finds.", "parametersJsonSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "q": {"type": ["string", "null"], "default": "all"},
                    "strict": {"type": "boolean"},
                    "$id": {"type": "string"},
                    "arguments": {"type": "object", "description": "Open object"},
                    "mode": {"oneOf": [{"const": "fast"}, {"const": "deep"}]},
                    "list": {"type": "array", "items": [{"type": "object", "properties": {}}]},
                },
            }},
            {"name": "finish", "description": "Zero-arg tool.", "parametersJsonSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }},
            {"name": "bare", "description": ""},
        ]}])
    );
    // With no function tools, `tools` and `toolConfig` are left out.
    for choice in [
        json!("required"),
        json!({"type": "function", "function": {"name": "f"}}),
    ] {
        let none = translated(json!({"tools": [{"type": "retrieval"}], "tool_choice": choice}));
        assert_eq!(none, json!({"contents": []}));
        let none = translated(json!({"tool_choice": choice}));
        assert_eq!(none, json!({"contents": []}));
    }
}

#[test]
fn cleaned_schema_preserves_literal_value_keywords_and_definitions_entry_names() {
    let body = translated(json!({
        "tools": [{
            "type": "function",
            "function": {
                "name": "configure",
                "description": "Configures options.",
                "parameters": {
                    "$schema": "https://json-schema.org/draft-07/schema#",
                    "type": "object",
                    "definitions": {
                        "strict": {
                            "type": "object",
                            "$schema": "inner-draft",
                            "$id": "inner-id",
                            "strict": true,
                            "properties": {
                                "flag": {"type": "boolean"}
                            }
                        },
                        "$id": {
                            "type": "string",
                            "$defs": {"unused": {}}
                        }
                    },
                    "properties": {
                        "default": {
                            "type": "object",
                            "$schema": "prop-schema",
                            "default": {"strict": true, "$id": "raw-id", "$defs": {"k": 1}}
                        },
                        "const_obj": {
                            "const": {"$schema": "keep-me", "strict": false, "$id": "x"}
                        },
                        "enum_objs": {
                            "enum": [
                                {"strict": true, "$defs": "literal"},
                                {"$id": "y"}
                            ]
                        },
                        "example_objs": {
                            "type": "object",
                            "examples": [{"strict": true, "$schema": "v1"}]
                        }
                    }
                }
            }
        }]
    }));
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
        json!({
            "type": "object",
            "definitions": {
                "strict": {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "boolean"}
                    }
                },
                "$id": {
                    "type": "string"
                }
            },
            "properties": {
                "default": {
                    "type": "object",
                    "default": {"strict": true, "$id": "raw-id", "$defs": {"k": 1}}
                },
                "const_obj": {
                    "const": {"$schema": "keep-me", "strict": false, "$id": "x"}
                },
                "enum_objs": {
                    "enum": [
                        {"strict": true, "$defs": "literal"},
                        {"$id": "y"}
                    ]
                },
                "example_objs": {
                    "type": "object",
                    "examples": [{"strict": true, "$schema": "v1"}]
                }
            }
        })
    );
}

#[test]
fn s16_18_tool_choice_becomes_tool_config() {
    let config = |choice: Value| {
        let mut chat = Map::new();
        let tool = json!({"type": "function", "function": {"name": "find"}});
        chat.insert("tools".to_owned(), json!([tool]));
        chat.insert("tool_choice".to_owned(), choice);
        request(&chat).get("toolConfig").cloned()
    };
    assert_eq!(
        config(json!("none")),
        Some(json!({"functionCallingConfig": {"mode": "NONE"}}))
    );
    assert_eq!(
        config(json!("required")),
        Some(json!({"functionCallingConfig": {"mode": "ANY"}}))
    );
    assert_eq!(
        config(json!({"type": "function", "function": {"name": "find"}})),
        Some(json!({"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["find"]}}))
    );
    assert_eq!(config(json!("auto")), None);
    assert_eq!(config(json!("other")), None);
    assert_eq!(config(json!({"type": "function"})), None);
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
