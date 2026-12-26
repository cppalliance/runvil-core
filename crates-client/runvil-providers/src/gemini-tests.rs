use crate::Dialect::Gemini;
use crate::test_support::{assistant, body, call};
use runvil_types::{
    BlockContent, ImageSource, Message, MessageBlock, MessageRole, ToolReply, ToolReplyPart,
};
use serde_json::json;

#[test]
fn contents_merge_adjacent_roles_and_preserve_media() {
    let image = MessageBlock::new(BlockContent::Image(ImageSource {
        url: "data:image/png;base64,AAAA".into(),
    }));
    let result = body(
        Gemini,
        vec![
            Message::system("one"),
            Message::system("two"),
            Message::user("a"),
            Message::assistant(""),
            Message::new(MessageRole::User, vec![image, MessageBlock::text("b")]),
            Message::assistant("c"),
            Message::assistant("d"),
        ],
    );
    assert_eq!(
        result,
        json!({
            "systemInstruction":{"parts":[{"text":"one\n\ntwo"}]},
            "contents":[{"role":"user","parts":[{"text":"a"},{"inlineData":{"mimeType":"image/png","data":"AAAA"}},{"text":"b"}]},
            {"role":"model","parts":[{"text":"c"},{"text":"d"}]}]
        })
    );
}

#[test]
fn implicit_cache_shaping_is_limited_to_large_plain_prefixes() {
    let large = "x".repeat(4096);
    let small = "y".repeat(4095);
    let short = body(
        Gemini,
        vec![
            Message::system(&small),
            Message::user(&small),
            Message::user("next"),
        ],
    );
    assert_eq!(
        short["contents"],
        json!([{"role":"user","parts":[{"text":small},{"text":"next"}]}])
    );
    let warm = body(Gemini, vec![Message::system(&large), Message::user("hi")]);
    assert_eq!(
        warm["contents"],
        json!([
            {"role":"user","parts":[{"text":" "}]},{"role":"model","parts":[{"text":" "}]},{"role":"user","parts":[{"text":"hi"}]}
        ])
    );
    assert_eq!(
        body(Gemini, vec![Message::system(&large)])["contents"],
        json!([])
    );
    let multi = body(
        Gemini,
        vec![
            Message::system(&large),
            Message::user("a"),
            Message::assistant("b"),
            Message::user("c"),
        ],
    );
    assert_eq!(multi["contents"].as_array().unwrap().len(), 3);
    let split = body(Gemini, vec![Message::user(&large), Message::user("next")]);
    assert_eq!(
        split["contents"],
        json!([
            {"role":"user","parts":[{"text":large}]},{"role":"model","parts":[{"text":" "}]},{"role":"user","parts":[{"text":"next"}]}
        ])
    );
}

#[test]
fn parallel_function_responses_stay_paired_despite_size_and_errors() {
    let large = "x".repeat(5000);
    let result = ToolReply {
        call_id: "b".into(),
        is_error: true,
        content: vec![
            ToolReplyPart::Text {
                text: "fail".into(),
            },
            ToolReplyPart::Image(ImageSource {
                url: "data:image/png;base64,AAAA".into(),
            }),
        ],
    };
    let encoded = body(
        Gemini,
        vec![
            Message::user("go"),
            assistant(vec![call("a", "first"), call("b", "second")]),
            Message::tool("a", &large),
            Message::tool_reply(result),
            Message::user("continue"),
        ],
    );
    assert_eq!(
        encoded["contents"][2],
        json!({"role":"user","parts":[
            {"functionResponse":{"name":"first","response":{"content":large}}},
            {"functionResponse":{"name":"second","response":{"error":"fail"},"parts":[{"inlineData":{"mimeType":"image/png","data":"AAAA"}}]}},
            {"text":"continue"}
        ]})
    );
}
