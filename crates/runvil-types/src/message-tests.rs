//! Role names and block wire formats.

use super::*;

#[test]
fn media_block_tags_describe_the_content() {
    for kind in ["image", "document"] {
        let wire = serde_json::json!({"type":kind, "url":"https://example.com/file"});
        let block = serde_json::from_value::<MessageBlock>(wire.clone()).unwrap();
        assert_eq!(serde_json::json!(block), wire);
    }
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
