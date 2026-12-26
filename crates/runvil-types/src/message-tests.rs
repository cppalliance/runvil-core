//! Message construction and role validation.

use serde_json::json;

use super::*;

#[test]
fn ordered_multimodal_blocks_survive_the_wire() {
    let multimodal = Message::new(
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
        serde_json::from_value::<Message>(wire).expect("image and text"),
        multimodal
    );
    assert_eq!(multimodal.content(), "");
    assert_eq!(multimodal.visible_text(), "look at this");
    let system = Message::system("be terse");
    assert_eq!(system.content(), "be terse");
    let plain = Message::user("hello");
    assert_eq!(
        json!(plain),
        json!({ "role": "user", "blocks": [{"type":"text","text":"hello"}] }),
    );
}

#[test]
fn each_constructor_names_its_role() {
    assert_eq!(Message::system("s").role(), MessageRole::System);
    assert_eq!(Message::user("u").role(), MessageRole::User);
    assert_eq!(Message::assistant("a").role(), MessageRole::Assistant);
    assert_eq!(Message::tool("call_1", "t").role(), MessageRole::Tool);
}

#[test]
fn a_role_round_trips_through_serde_as_its_lowercase_name() {
    for (role, wire) in [
        (MessageRole::System, "\"system\""),
        (MessageRole::User, "\"user\""),
        (MessageRole::Assistant, "\"assistant\""),
        (MessageRole::Tool, "\"tool\""),
    ] {
        assert_eq!(
            serde_json::to_string(&role).expect("a role serializes"),
            wire
        );
        assert_eq!(
            serde_json::from_str::<MessageRole>(wire).expect("a role deserializes"),
            role
        );
        assert_eq!(format!("\"{}\"", role.as_str()), wire);
        assert_eq!(role.to_string(), role.as_str());
    }
    assert!(
        serde_json::from_str::<MessageRole>("\"System\"").is_err(),
        "the wire names are exact, never case-folded"
    );
}

#[test]
fn a_role_parses_from_its_name_and_a_refusal_lists_the_accepted_roles() {
    for role in [
        MessageRole::System,
        MessageRole::User,
        MessageRole::Assistant,
        MessageRole::Tool,
    ] {
        assert_eq!(role.as_str().parse::<MessageRole>(), Ok(role));
    }
    let error = "wizard"
        .parse::<MessageRole>()
        .expect_err("an unknown role is refused");
    let text = "invalid role `wizard`: required one of `system`, `user`, `assistant`, `tool`";
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from("wizard"))
    );
    assert_eq!(error.message, text);
    assert_eq!(error.prose, text);
    assert_eq!(error.at, None);
}
