use crate::Dialect::Gemini;
use crate::test_support::{assistant, body, call};
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, ImageSource, MessageBlock, MessageRole, ToolReply, ToolReplyPart,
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
            SharedItem::system("one"),
            SharedItem::system("two"),
            SharedItem::user("a"),
            SharedItem::assistant(""),
            SharedItem::new(MessageRole::User, vec![image, MessageBlock::text("b")]),
            SharedItem::assistant("c"),
            SharedItem::assistant("d"),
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
            SharedItem::system(&small),
            SharedItem::user(&small),
            SharedItem::user("next"),
        ],
    );
    assert_eq!(
        short["contents"],
        json!([{"role":"user","parts":[{"text":small},{"text":"next"}]}])
    );
    let warm = body(
        Gemini,
        vec![SharedItem::system(&large), SharedItem::user("hi")],
    );
    assert_eq!(
        warm["contents"],
        json!([
            {"role":"user","parts":[{"text":" "}]},{"role":"model","parts":[{"text":" "}]},{"role":"user","parts":[{"text":"hi"}]}
        ])
    );
    assert_eq!(
        body(Gemini, vec![SharedItem::system(&large)])["contents"],
        json!([])
    );
    let multi = body(
        Gemini,
        vec![
            SharedItem::system(&large),
            SharedItem::user("a"),
            SharedItem::assistant("b"),
            SharedItem::user("c"),
        ],
    );
    assert_eq!(multi["contents"].as_array().unwrap().len(), 3);
    let split = body(
        Gemini,
        vec![SharedItem::user(&large), SharedItem::user("next")],
    );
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
            SharedItem::user("go"),
            assistant(vec![call("a", "first"), call("b", "second")]),
            SharedItem::tool("a", &large),
            SharedItem::tool_reply(result),
            SharedItem::user("continue"),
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
