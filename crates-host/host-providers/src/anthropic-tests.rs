use crate::Dialect::Anthropic;
use crate::test_support::{assistant, body, call, signed_turn};
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, ImageSource, MessageBlock, MessageRole, ToolReply, ToolReplyPart,
};
use serde_json::json;

#[test]
fn signed_turn_becomes_the_exact_next_request() {
    let reply = signed_turn();
    let mut history = vec![SharedItem::user("Which version?")];
    let result = ToolReply::text(reply.pending_calls()[0], "1.2");
    history.extend(reply.exchange(vec![result]).unwrap());
    assert_eq!(
        body(Anthropic, history),
        json!({
            "model":"m","stream":true,"max_tokens":4096,
            "messages":[
                {"role":"user","content":[{"type":"text","text":"Which version?"}]},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"","signature":"sig-A"},
                    {"type":"text","text":"I'll check VERSION."},
                    {"type":"tool_use","id":"toolu_7","name":"read_file","input":{"path":"VERSION"}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_7","content":"1.2"}]}
            ]
        })
    );
}

#[test]
fn system_text_joins_and_empty_text_skips_without_splitting_roles() {
    let encoded = body(
        Anthropic,
        vec![
            SharedItem::system("s"),
            SharedItem::user("a"),
            SharedItem::assistant(""),
            SharedItem::user(""),
            SharedItem::user("b"),
            SharedItem::assistant("c"),
            SharedItem::system("t"),
            SharedItem::assistant("d"),
        ],
    );
    assert_eq!(encoded["system"], "s\n\nt");
    assert_eq!(
        encoded["messages"],
        json!([
            {"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]},
            {"role":"assistant","content":[{"type":"text","text":"c"},{"type":"text","text":"d"}]}
        ])
    );
}

#[test]
fn ordered_error_parts_and_parallel_results_share_one_user_turn() {
    let url = "https://example.com/image.png";
    let result = ToolReply {
        call_id: "b".into(),
        is_error: true,
        content: vec![
            ToolReplyPart::Text { text: "one".into() },
            ToolReplyPart::Image(ImageSource { url: url.into() }),
            ToolReplyPart::Text { text: "two".into() },
        ],
    };
    let encoded = body(
        Anthropic,
        vec![
            SharedItem::new(
                MessageRole::User,
                vec![MessageBlock::new(BlockContent::Image(ImageSource {
                    url: "data:image/png;base64,AAAA".into(),
                }))],
            ),
            assistant(vec![
                MessageBlock::text(""),
                call("a", "first"),
                call("b", "second"),
            ]),
            SharedItem::tool("a", ""),
            SharedItem::tool_reply(result),
            SharedItem::user("then"),
        ],
    );
    assert_eq!(
        encoded["messages"][0]["content"][0],
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}})
    );
    assert_eq!(
        encoded["messages"][1]["content"].as_array().unwrap().len(),
        2
    );
    assert_eq!(
        encoded["messages"][2],
        json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":"a","content":""},
            {"type":"tool_result","tool_use_id":"b","is_error":true,"content":[
                {"type":"text","text":"one"},{"type":"image","source":{"type":"url","url":url}},{"type":"text","text":"two"}
            ]},{"type":"text","text":"then"}
        ]})
    );
}

#[test]
fn cache_checkpoints_follow_byte_thresholds_and_avoid_blank_text() {
    let short = "a".repeat(4095);
    let large = "é".repeat(2048);
    for system in [short.clone(), " ".repeat(4096)] {
        let encoded = body(
            Anthropic,
            vec![
                SharedItem::system(&system),
                SharedItem::user(&short),
                SharedItem::assistant("a"),
            ],
        );
        assert_eq!(encoded["system"], system);
        assert!(!encoded.to_string().contains("cache_control"));
    }
    let encoded = body(
        Anthropic,
        vec![
            SharedItem::system(&large),
            SharedItem::user(&large),
            SharedItem::assistant("ok"),
            SharedItem::user(&large),
            SharedItem::user("next"),
        ],
    );
    for value in [
        &encoded["system"][0],
        &encoded["messages"][1]["content"][0],
        &encoded["messages"][2]["content"][0],
    ] {
        assert_eq!(value["cache_control"], json!({"type":"ephemeral"}));
    }
    assert!(
        encoded["messages"][2]["content"][1]
            .get("cache_control")
            .is_none()
    );
    let tools = body(
        Anthropic,
        vec![
            assistant(vec![call("a", "read")]),
            SharedItem::tool("a", large),
            assistant(vec![call("b", "find")]),
            SharedItem::tool("b", "done"),
        ],
    );
    assert_eq!(
        tools["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert!(
        tools["messages"][3]["content"][0]
            .get("cache_control")
            .is_none()
    );
}
