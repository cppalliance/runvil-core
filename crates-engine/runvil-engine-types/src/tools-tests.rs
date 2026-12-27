//! Tests for the tool catalog and call origins.

use runvil_types::{Error, ErrorCode, ToolCaller, ToolDescriptor, ToolId};
use serde_json::json;

use super::{ToolCallOrigin, ToolCatalog};
use crate::test_support::{assert_send_sync, assert_wire, round_trip};

fn inspect_id() -> ToolId {
    ToolId::parse("fixtures/tools/inspect").expect("fixture id is valid")
}

/// The fixture tool info: the `inspect` tool as data.
fn inspect_info() -> ToolDescriptor {
    inspect_id().into_tool_info(
        "Inspect a fixture.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
    )
}

/// A catalog fixture tool info under `fixtures/tools/<id_name>`, described
/// as `id_name`.
fn catalog_info(id_name: &str) -> ToolDescriptor {
    ToolId::parse(&format!("fixtures/tools/{id_name}"))
        .expect("fixture id is valid")
        .into_tool_info(id_name, json!({"type": "object"}))
}

#[test]
fn tool_catalog_is_send_and_sync() {
    // The public catalog must stay `Send + Sync` so downstream callers can
    // share it across tasks; a representation change that dropped either
    // auto trait would fail to compile here.
    assert_send_sync::<ToolCatalog>();
}

#[test]
fn a_tool_error_shows_its_text_as_message_and_prose_and_keeps_a_cause_out_of_the_prose() {
    let error = Error::from_text(ErrorCode::ToolBackend, "backend failed");
    assert_eq!(error.code, ErrorCode::ToolBackend);
    assert_eq!(error.message, "backend failed");
    assert_eq!(error.prose, "backend failed");

    let caused = error.with_cause(&std::io::Error::other("boom"));
    assert_eq!(
        caused.prose, "backend failed",
        "a cause never reaches the prose the model reads"
    );
    assert!(
        caused.message.contains("boom"),
        "the message holds the cause: {}",
        caused.message
    );
}

#[test]
fn an_empty_catalog_builds_and_holds_no_tools() {
    let catalog = ToolCatalog::new([]).expect("an empty catalog builds");
    assert!(catalog.tools().is_empty());
}

#[test]
fn a_tool_info_has_the_tools_surface_and_round_trips_through_serde() {
    // The tool info is the tool as data: identity, description, schema,
    // and the output kind, so a catalog built from `ToolDescriptor` values holds
    // no implementation and round-trips through serde.
    let info = inspect_info();
    assert_eq!(
        ToolId::from_tool_info(&info).expect("valid id"),
        inspect_id()
    );
    assert_eq!(info.pack(), Some("fixtures"));
    assert_eq!(info.name(), "tools/inspect");
    assert_eq!(info.description, "Inspect a fixture.");
    assert_eq!(info.input_schema["required"], json!(["path"]));
    assert!(
        !info.structured_output,
        "a tool info that does not declare structured output stays plain text"
    );
    assert_eq!(round_trip(&info), info);
}

#[test]
fn tool_info_flags_and_wire_name_round_trip_through_serde() {
    let base = inspect_info();
    assert!(!base.survives_stop);
    assert!(!base.changes_files);
    assert!(!base.model_only_call);
    assert!(!base.structured_output);
    assert!(!base.describes_tools);

    for (info, key) in [
        (inspect_info().with_survives_stop(true), "survives_stop"),
        (inspect_info().with_changes_files(true), "changes_files"),
        (inspect_info().with_model_only_call(true), "model_only_call"),
        (
            inspect_info().with_structured_output(true),
            "structured_output",
        ),
        (inspect_info().with_describes_tools(true), "describes_tools"),
    ] {
        assert_eq!(round_trip(&info), info, "{key}");
        let canonical = serde_json::to_value(&info).expect("a tool info converts to a JSON value");
        assert_eq!(canonical[key], json!(true), "{key}");
    }

    let info = inspect_info().with_wire_name("inspect");
    assert_eq!(info.wire_name.as_deref(), Some("inspect"));
    let canonical = serde_json::to_value(&info).expect("a tool info converts to a JSON value");
    assert_wire(
        &canonical,
        r#"{"description":"Inspect a fixture.","input_schema":{"properties":{"path":{"type":"string"}},"required":["path"],"type":"object"},"name":"tools/inspect","pack":"fixtures","wire_name":"inspect"}"#,
    );
    let back: ToolDescriptor =
        serde_json::from_value(canonical).expect("the canonical form reads back");
    assert_eq!(back, info);
    assert_eq!(round_trip(&info), info);
}

#[test]
fn a_script_origin_rejects_a_model_at_construction_and_on_the_wire() {
    let script = ToolCallOrigin::new("Chat", ToolCaller::Script);
    assert_eq!(
        script.with_model("fast").unwrap_err().code,
        ErrorCode::InvalidValue
    );
    let line = r#"{"section":"Chat","caller":"script","model":"fast"}"#;
    assert!(serde_json::from_str::<ToolCallOrigin>(line).is_err());
}

#[test]
fn tool_call_origin_serializes_and_deserializes_in_canonical_shape() {
    let bare_model = ToolCallOrigin::new("Chat", ToolCaller::Model);
    assert_wire(&bare_model, r#"{"section":"Chat","caller":"model"}"#);
    assert_eq!(
        (bare_model.caller(), bare_model.model()),
        (ToolCaller::Model, None)
    );

    let line = r#"{"section":"Chat","caller":"script"}"#;
    let bare_script: ToolCallOrigin =
        serde_json::from_str(line).expect("an origin without entry or model deserializes");
    assert_eq!(
        (bare_script.entry.as_deref(), bare_script.model()),
        (None, None)
    );
    assert_wire(&bare_script, line);

    let with_entry = ToolCallOrigin::new("Chat", ToolCaller::Script).with_entry("0.1");
    let value = serde_json::to_value(&with_entry).expect("an origin converts to a JSON value");
    assert!(
        value.get("execution").is_none(),
        "an origin names no run label: {value}"
    );

    let full = ToolCallOrigin::new("Chat", ToolCaller::Model)
        .with_entry("0.1")
        .with_model("test-model")
        .unwrap();
    assert_wire(
        &full,
        r#"{"section":"Chat","caller":"model","entry":"0.1","model":"test-model"}"#,
    );
}

#[test]
fn catalog_lookup_matches_the_whole_tool_id() {
    let catalog = ToolCatalog::new([inspect_info()]).expect("unique catalog");

    let found = catalog
        .get(&inspect_id())
        .expect("the stable identity should resolve");
    assert_eq!(found.description, "Inspect a fixture.");
    assert!(
        catalog
            .get(&ToolId::parse("other/inspect").expect("valid id"))
            .is_none(),
        "a tool's last segment alone must not resolve it"
    );
}

#[test]
fn catalog_preserves_order_and_first_match_lookup() {
    let catalog = ToolCatalog::new([catalog_info("inspect"), catalog_info("summarize")])
        .expect("distinct identities build a catalog");

    assert_eq!(
        catalog
            .tools()
            .iter()
            .map(|(id, _)| id.to_string())
            .collect::<Vec<_>>(),
        ["fixtures/tools/inspect", "fixtures/tools/summarize"]
    );
    assert_eq!(catalog.tools().len(), 2);
    assert_eq!(
        catalog
            .get(&inspect_id())
            .expect("the identity should resolve")
            .description,
        "inspect",
    );
}

#[test]
fn catalog_stops_at_the_first_duplicate_without_reading_the_tail() {
    let mut tools = ["z", "a", "z", "later"].into_iter().map(catalog_info);
    let error = ToolCatalog::new(&mut tools).expect_err("the third tool repeats the first");
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(
        error.message,
        "duplicate tool identity `fixtures/tools/z` in the tool catalog"
    );
    assert_eq!(tools.next(), Some(catalog_info("later")));
}

#[test]
fn catalog_rejects_duplicate_tool_ids() {
    let error = ToolCatalog::new([catalog_info("inspect"), catalog_info("inspect")])
        .expect_err("a repeated tool identity must be rejected at catalog construction");
    assert_eq!(
        error.to_string(),
        "duplicate tool identity `fixtures/tools/inspect` in the tool catalog",
        "the error must name the duplicated identity"
    );
}
