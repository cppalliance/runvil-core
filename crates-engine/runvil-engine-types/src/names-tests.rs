//! Tests for `GlobalName` parsing and its rejection messages, for the alias
//! grammar, and for the error every id type and catalog rejects with.

use std::num::NonZeroU32;

use serde_json::{Value, json};

use super::{GlobalName, is_alias};
use crate::error::{Error, ErrorCode, ErrorFact};
use crate::ids::{ChainId, TaskId};
use crate::models::{ModelCatalog, ModelId, ModelInfo, ThinkingMode};
use crate::packs::PackId;
use crate::tools::{ToolCatalog, ToolId};

/// Asserts `error` is an invalid value that names `rejected` and keeps
/// `message` as its message.
fn assert_invalid_id(error: &Error, rejected: &str, message: &str) {
    assert_eq!(error.code, ErrorCode::InvalidValue, "{error:?}");
    assert_eq!(error.facts.len(), 1, "{error:?}");
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from(rejected)),
        "{error:?}"
    );
    assert_eq!(error.message, message, "{error:?}");
    assert_eq!(error.prose, ErrorCode::InvalidValue.prose(), "{error:?}");
    assert_eq!(error.at, None, "{error:?}");
}

#[test]
fn every_id_type_rejects_with_an_invalid_value_naming_the_input() {
    let rejected = |result: Result<(), Error>| result.expect_err("the id must be rejected");
    assert_invalid_id(
        &rejected(GlobalName::parse("Web").map(drop)),
        "Web",
        "invalid global name: segments may contain only lowercase ASCII letters, digits, '-', \
         '_', '.'",
    );
    assert_invalid_id(
        &rejected(PackId::parse("a/b").map(drop)),
        "a/b",
        "invalid Pack id: a Pack id is one segment, such as `web`, with no '/'",
    );
    assert_invalid_id(
        &rejected(ToolId::parse("web").map(drop)),
        "web",
        "invalid tool id: a tool id has two or more segments, its Pack's name first, such as \
         `web/fetch`",
    );
    assert_invalid_id(
        &rejected("0.".parse::<ChainId>().map(drop)),
        "0.",
        "invalid chain id `0.`: required a dot-separated path of decimal components",
    );
    assert_invalid_id(
        &rejected("x".parse::<TaskId>().map(drop)),
        "x",
        "invalid chain id `x`: required a dot-separated path of decimal components",
    );
    assert_invalid_id(
        &rejected(ModelId::new("test", "").map(drop)),
        "",
        "invalid model id: name must not be empty",
    );
    assert_invalid_id(
        &rejected(ModelId::new("test", "\u{85}").map(drop)),
        "\u{85}",
        "invalid model id: name must not contain a control character",
    );
    assert_invalid_id(
        &rejected(ModelId::new("local", " \u{2003} ").map(drop)),
        " \u{2003} ",
        "invalid model id: name must not be blank",
    );
}

#[test]
fn a_catalog_that_repeats_an_id_rejects_with_an_invalid_value_naming_it() {
    let tool = || {
        ToolId::parse("web/fetch")
            .expect("a valid tool id")
            .into_tool_info("Fetches a page.", json!({ "type": "object" }))
    };
    assert_invalid_id(
        &ToolCatalog::new([tool(), tool()]).expect_err("a repeated tool id is refused"),
        "web/fetch",
        "duplicate tool identity `web/fetch` in the tool catalog",
    );
    let model = || {
        ModelInfo::new(
            ModelId::new("test", "small").expect("a valid model id"),
            "A small model.",
            NonZeroU32::MIN,
            ThinkingMode::Never,
        )
    };
    assert_invalid_id(
        &ModelCatalog::new([model(), model()]).expect_err("a repeated model id is refused"),
        "test/small",
        "duplicate model identity in catalog: test/small",
    );
}

const EMPTY: &str = "invalid global name: segments must not be empty";
const CONTROL: &str = "invalid global name: segments must not contain a control character";
const CHARSET: &str =
    "invalid global name: segments may contain only lowercase ASCII letters, digits, '-', '_', '.'";

const VALID_GLOBAL_NAMES: &[(&str, &[&str])] = &[
    ("web", &["web"]),
    ("web/fetch", &["web", "fetch"]),
    ("web/fetch/deep", &["web", "fetch", "deep"]),
    (
        "github/issues/create/v2",
        &["github", "issues", "create", "v2"],
    ),
    (
        "org.rustalliance/my-pack/v1_2.tool",
        &["org.rustalliance", "my-pack", "v1_2.tool"],
    ),
    ("1leading-digit/0_tool", &["1leading-digit", "0_tool"]),
];

const INVALID_GLOBAL_NAMES: &[(&str, &str)] = &[
    ("", EMPTY),
    ("runvil//web", EMPTY),
    ("/web", EMPTY),
    ("web/", EMPTY),
    ("Web", CHARSET),
    ("web/Fetch", CHARSET),
    ("web@2", CHARSET),
    ("we b", CHARSET),
    ("w\u{e9}b", CHARSET),
    ("we\tb", CONTROL),
    ("web\u{7f}", CONTROL),
];

const VALID_PACK_IDS: &[&str] = &["web", "user-input", "subagents", "1pack", "my-pack_v1.2"];

const INVALID_PACK_IDS: &[(&str, &str)] = &[
    (
        "a/b",
        "invalid Pack id: a Pack id is one segment, such as `web`, with no '/'",
    ),
    (
        "runvil/web",
        "invalid Pack id: a Pack id is one segment, such as `web`, with no '/'",
    ),
    ("", "invalid Pack id: segments must not be empty"),
    (
        "Web",
        "invalid Pack id: segments may contain only lowercase ASCII letters, digits, '-', '_', '.'",
    ),
    (
        "web@2",
        "invalid Pack id: segments may contain only lowercase ASCII letters, digits, '-', '_', '.'",
    ),
    (
        "we\tb",
        "invalid Pack id: segments must not contain a control character",
    ),
];

#[test]
fn global_names_and_pack_ids_parse_round_trip_and_reject_invalid_inputs() {
    for &(raw, expected_segments) in VALID_GLOBAL_NAMES {
        let name = GlobalName::parse(raw).expect("a valid global name");
        assert_eq!(name.segments(), expected_segments, "{raw}");
        assert_eq!(name.to_string(), raw);
        assert_eq!(
            raw.parse::<GlobalName>()
                .expect("FromStr agrees with parse"),
            name
        );
    }
    for &(raw, expected_message) in INVALID_GLOBAL_NAMES {
        let error = GlobalName::parse(raw).expect_err("the global name must be rejected");
        assert_invalid_id(&error, raw, expected_message);
        assert_eq!(
            raw.parse::<GlobalName>()
                .expect_err("FromStr agrees with parse"),
            error
        );
    }
    for &raw in VALID_PACK_IDS {
        let id = PackId::parse(raw).expect("a valid Pack id");
        assert_eq!(id.to_string(), raw);
        assert_eq!(
            raw.parse::<PackId>().expect("FromStr agrees with parse"),
            id
        );
    }
    for &(raw, expected_message) in INVALID_PACK_IDS {
        let error = PackId::parse(raw).expect_err("the Pack id must be rejected");
        assert_invalid_id(&error, raw, expected_message);
        assert_eq!(
            raw.parse::<PackId>()
                .expect_err("FromStr agrees with parse"),
            error
        );
    }
}

#[test]
fn is_alias_follows_the_alias_grammar() {
    let len_63 = "z".repeat(63);
    let len_64 = "z".repeat(64);
    let len_65 = "a".repeat(65);
    for name in [
        "a",
        "A",
        "search",
        "web_fetch",
        "web-fetch2",
        "a_b-1",
        &len_63,
        &len_64,
    ] {
        assert!(is_alias(name), "{name:?} must be an alias");
    }
    for name in [
        "",
        "1search",
        "_search",
        "-search",
        "web fetch",
        "web.fetch",
        "web/fetch",
        "\u{e9}",
        &len_65,
    ] {
        assert!(!is_alias(name), "{name:?} must not be an alias");
    }
}
