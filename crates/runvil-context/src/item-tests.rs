//! Shared item construction, ownership and wire representation.

use runvil_types::ImageSource;
use serde_json::json;

use super::*;

#[test]
fn ordered_multimodal_blocks_survive_the_wire() {
    let multimodal = SharedItem::new(
        MessageRole::User,
        vec![
            MessageBlock::text("look at this"),
            MessageBlock::new(BlockContent::Image(ImageSource {
                url: "data:image/png;base64,AAAA".into(),
            })),
        ],
    );
    let wire = json!({"role": "user", "blocks": [
        { "type": "text", "text": "look at this" },
        { "type": "image", "url": "data:image/png;base64,AAAA" },
    ]});
    assert_eq!(json!(multimodal), wire);
    assert_eq!(
        serde_json::from_value::<SharedItem>(wire).expect("image and text"),
        multimodal
    );
    assert_eq!(multimodal.content(), "");
    assert_eq!(multimodal.visible_text(), "look at this");
    let system = SharedItem::system("be terse");
    assert_eq!(system.content(), "be terse");
    let plain = SharedItem::user("hello");
    assert_eq!(
        json!(plain),
        json!({ "role": "user", "blocks": [{"type":"text","text":"hello"}] }),
    );
}

#[test]
fn each_constructor_names_its_role() {
    assert_eq!(SharedItem::system("s").role(), MessageRole::System);
    assert_eq!(SharedItem::user("u").role(), MessageRole::User);
    assert_eq!(SharedItem::assistant("a").role(), MessageRole::Assistant);
    assert_eq!(SharedItem::tool("call_1", "t").role(), MessageRole::Tool);
}

#[test]
fn cloning_shares_the_entire_item_and_replacing_replay_keeps_the_same_blocks() {
    let original = SharedItem::assistant("answer");
    let signed = original.clone().with_replay(ProviderReplayData {
        provider: "test".into(),
        format: "signature".into(),
        payload: json!({"value": "signed"}),
    });
    assert!(std::ptr::eq(
        &raw const original.blocks,
        &raw const signed.blocks
    ));
    assert_ne!(original, signed);
    let snapshot = signed.clone();
    assert!(std::ptr::eq(&raw const *signed, &raw const *snapshot));
    assert_eq!(signed.with_replay(None), original);
}
