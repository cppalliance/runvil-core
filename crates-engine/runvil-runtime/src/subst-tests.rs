//! Regression coverage for `{{ }}` prose substitution: the resolution
//! of the `args`, `item`, `var`, `sys`, and bare-global sources, the
//! escape grammar, path segment validation, and the failure reasons.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use runvil_types::{ErrorCode, ErrorFact, SourceSpan};
use serde_json::json;

use super::*;

#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature must match the globals-lookup callback type"
)]
fn no_globals(_: &[&str]) -> Result<GlobalLookup> {
    Ok(GlobalLookup::MissingGlobal)
}

const PROSE_LINE: NonZeroU32 = NonZeroU32::new(7).expect("7 is non-zero");

static STOCK_ARGS: LazyLock<Value> = LazyLock::new(|| {
    json!({
        "name": "Acme Corp",
        "limit": 3,
        "row": { "a": 1 },
        "tags": ["x", "y"],
        "none": null,
    })
});

fn sub_stock(prose: &str, var: &Value, sys: &Value) -> Result<String> {
    substitute(
        prose,
        &STOCK_ARGS,
        None,
        var,
        sys,
        &no_globals,
        "prompt",
        Some(PROSE_LINE),
    )
}

fn run(prose: &str) -> Result<String> {
    let var = json!({
        "kind": "library",
        "count": 3,
        "row": { "a": 1 },
        "arr": [1, 2, 3],
        "empty_obj": {},
        "empty_arr": [],
    });
    let sys = json!({ "when": "2026-07-29T00:00:00Z", "id": 1 });
    sub_stock(prose, &var, &sys)
}

fn err_of(prose: &str) -> Error {
    let var = json!({ "kind": "library", "row": { "a": 1 }, "arr": [1, 2], "n": Value::Null });
    let sys = json!({ "id": 1 });
    let item = json!("i");
    substitute(
        prose,
        &STOCK_ARGS,
        Some(&item),
        &var,
        &sys,
        &no_globals,
        "prompt",
        Some(PROSE_LINE),
    )
    .expect_err("expected substitution failure")
}

fn reason(error: &Error) -> Option<&str> {
    error.facts.get(&ErrorFact::Reason)?.as_str()
}

#[test]
fn replacement_writes_once_to_the_existing_prose_and_errors_leave_it_alone() {
    let mut out = String::with_capacity(256);
    out.push_str("prefix ");
    let buffer = out.as_ptr();
    let null = Value::Null;
    let var = json!({ "text": "{{ args.name }}", "object": { "key": "é" } });
    for path in ["var.text", "var.object", "item"] {
        resolve(
            &mut out,
            path,
            0,
            &STOCK_ARGS,
            Some(&null),
            &var,
            &null,
            &no_globals,
        )
        .expect("replacement");
    }
    let err = resolve(
        &mut out,
        "args.none",
        0,
        &STOCK_ARGS,
        Some(&null),
        &var,
        &null,
        &no_globals,
    )
    .expect_err("only a bare item permits null");
    assert_eq!(reason(&err), Some("null_value"));
    assert_eq!(out, r#"prefix {{ args.name }}{"key":"é"}null"#);
    assert_eq!(out.as_ptr(), buffer);
}

#[test]
fn substitution_diagnostics_escape_and_bound_the_placeholder() {
    let hostile = format!("var.{}", "x".repeat(500));
    let preview = path_preview(&hostile);
    assert!(preview.chars().count() <= 83);
    assert!(preview.ends_with("..."));

    let multibyte = format!("var.{}", "é".repeat(90));
    let preview_utf8 = path_preview(&multibyte);
    assert_eq!(preview_utf8.chars().count(), 83);
    assert!(preview_utf8.ends_with("..."));

    let with_controls = path_preview("var.a\nb\tc");
    assert!(!with_controls.contains('\n') && !with_controls.contains('\t'));
    assert!(with_controls.contains("\\n") && with_controls.contains("\\t"));
    assert_eq!(path_preview("var.a\u{1b}b"), "var.a\\u{001b}b");

    let at_the_bound = "x".repeat(80);
    assert_eq!(path_preview(&at_the_bound), at_the_bound);
}

const SUBST_OK: &[(&str, &str)] = &[
    ("hi {{args.name}}!", "hi Acme Corp!"),
    ("at most {{args.limit}}", "at most 3"),
    (
        "cell={{args.row.a}} row={{args.row}} tags={{args.tags}}",
        "cell=1 row={\"a\":1} tags=[\"x\",\"y\"]",
    ),
    (
        "got {{args}}",
        "got {\"limit\":3,\"name\":\"Acme Corp\",\"none\":null,\"row\":{\"a\":1},\"tags\":[\"x\",\"y\"]}",
    ),
    ("a {{var.kind}} paper", "a library paper"),
    ("{{var.count}}", "3"),
    ("{{var.row}}", "{\"a\":1}"),
    ("{{var.row.a}}", "1"),
    ("{{var.arr}}", "[1,2,3]"),
    ("{{var.empty_obj}}", "{}"),
    ("{{var.empty_arr}}", "[]"),
    ("id {{sys.id}}", "id 1"),
    ("at {{sys.when}}", "at 2026-07-29T00:00:00Z"),
    ("plain text", "plain text"),
    ("a { b } c {", "a { b } c {"),
    (r"literal \{{ args }} here", "literal {{ args }} here"),
    (r"close \}} brace", "close }} brace"),
    (r"back \\ slash", r"back \ slash"),
    (r"\{{x}}{{args.name}}", "{{x}}Acme Corp"),
    (r"a\b", r"a\b"),
    ("trailing\\", "trailing\\"),
];

#[test]
fn resolves_placeholders_and_escapes() {
    for &(prose, expected) in SUBST_OK {
        assert_eq!(run(prose).unwrap(), expected, "prose: {prose:?}");
    }
    let empty = json!({});
    assert_eq!(
        substitute(
            "got {{args}}",
            &empty,
            None,
            &empty,
            &empty,
            &no_globals,
            "prompt",
            Some(PROSE_LINE),
        )
        .unwrap(),
        "got {}"
    );
}

const SUBST_ERR: &[(&str, &str, Option<&str>)] = &[
    (
        "{{args.query}}",
        "missing_key",
        Some("missing {{args.query}} [MissingKey at byte 0]"),
    ),
    (
        "{{args.row.b}}",
        "missing_key",
        Some("missing {{args.row.b}} [MissingKey at byte 0]"),
    ),
    (
        "{{args.name.x}}",
        "missing_key",
        Some("missing {{args.name.x}} [MissingKey at byte 0]"),
    ),
    (
        "{{args.none}}",
        "null_value",
        Some("{{args.none}} resolves to JSON null [NullValue at byte 0]"),
    ),
    ("{{var.n}}", "null_value", None),
    ("{{var.nope}}", "missing_key", None),
    ("{{var.empty_obj.a.b}}", "missing_key", None),
    ("{{var.empty_arr.0}}", "missing_key", None),
    (
        "{{sys.bogus}}",
        "missing_key",
        Some("missing {{sys.bogus}} [MissingKey at byte 0]"),
    ),
    ("open {{args", "unclosed", None),
    ("{{ var.x }}", "whitespace", None),
    ("{{args.name }}", "whitespace", None),
    ("{{ args.name}}", "whitespace", None),
    ("{{var. .x}}", "whitespace", None),
    ("{{var.\tx}}", "whitespace", None),
    ("{{var.\nx}}", "whitespace", None),
    ("{{}}", "empty_segment", None),
    ("{{var.}}", "empty_segment", None),
    ("{{var..x}}", "empty_segment", None),
    ("{{var.x.}}", "empty_segment", None),
    ("{{prose}}", "serialize", None),
    (
        "prefix {{ghost.x}}",
        "unknown_namespace",
        Some("unknown namespace or global 'ghost' in {{ghost.x}} [UnknownNamespace at byte 7]"),
    ),
    ("{{ghost}}", "unknown_namespace", None),
    ("{{reply}}", "unknown_namespace", None),
    ("{{var}}", "bad_path", None),
    ("{{sys}}", "bad_path", None),
    (
        "{{item.x}}",
        "missing_key",
        Some("missing {{item.x}} [MissingKey at byte 0]"),
    ),
];

#[test]
fn rejects_invalid_placeholders_with_structured_reasons() {
    for &(prose, expected_reason, expected_msg) in SUBST_ERR {
        let e = err_of(prose);
        assert_eq!(reason(&e), Some(expected_reason), "prose: {prose:?}");
        if let Some(msg) = expected_msg {
            assert_eq!(e.message, msg, "prose: {prose:?}");
        }
    }
}

#[test]
fn replacement_produced_delimiters_are_not_resubstituted() {
    let var = json!({ "payload": "{{ args.name }}" });
    let sys = json!({});
    let args = json!({ "name": "SECRET" });
    let out = substitute(
        "value: {{var.payload}}",
        &args,
        None,
        &var,
        &sys,
        &no_globals,
        "prompt",
        Some(PROSE_LINE),
    )
    .unwrap();
    assert_eq!(out, "value: {{ args.name }}");
}

#[test]
fn a_failure_is_a_substitution_error_with_its_reason_fact_and_lua_kind() {
    let e = err_of("see {{var.nope}}");
    let detail = "missing {{var.nope}}";
    assert_eq!(e.code, ErrorCode::Substitution);
    assert_eq!(e.message, format!("{detail} [MissingKey at byte 4]"));
    assert_eq!(
        e.prose,
        format!("{detail}. {}", ErrorCode::Substitution.prose())
    );
    assert_eq!(
        e.facts,
        BTreeMap::from([(ErrorFact::Reason, Value::from("missing_key"))])
    );
    assert_eq!(e.at, Some(SourceSpan::line("prompt", PROSE_LINE)));
    assert_eq!(runvil_lua::error_kind(&e), runvil_lua::ErrorKind::Lua);
    assert_eq!(runvil_lua::error_fields(&e), Vec::new());
}

#[test]
fn a_null_value_names_the_escaped_path_in_the_message_and_prose() {
    let ws_key = format!("a\n{}", "x".repeat(90));
    let ws_var = json!({ &ws_key: null });
    let ws_err =
        sub_stock(&format!("\u{e9} {{{{var.{ws_key}}}}}"), &ws_var, &json!({})).unwrap_err();
    assert_eq!(reason(&ws_err), Some("whitespace"));

    let key = format!("a\u{1b}{}", "x".repeat(90));
    let var = json!({ &key: null });
    let e = sub_stock(&format!("\u{e9} {{{{var.{key}}}}}"), &var, &json!({})).unwrap_err();
    let detail = format!(
        "{{{{var.a\\u{{001b}}{}...}}}} resolves to JSON null",
        "x".repeat(74)
    );
    assert_eq!(reason(&e), Some("null_value"));
    assert_eq!(e.message, format!("{detail} [NullValue at byte 3]"));
    assert_eq!(
        e.prose,
        format!("{detail}. {}", ErrorCode::Substitution.prose())
    );
}

#[test]
fn a_failure_is_placed_on_its_placeholders_line_of_the_prose() {
    let empty = json!({});
    for (prose, newlines) in [
        ("one\ntwo {{var.nope}}", 1),
        ("one\n\nthree\n{{unclosed", 3),
    ] {
        let e = sub_stock(prose, &empty, &empty).expect_err("the placeholder fails");
        assert_eq!(
            e.at.map(|at| at.start_line.get()),
            Some(PROSE_LINE.get() + newlines),
            "{prose:?}"
        );
    }
    assert_eq!(
        substitute(
            "{{var.nope}}",
            &STOCK_ARGS,
            None,
            &empty,
            &empty,
            &no_globals,
            "prompt",
            None,
        )
        .expect_err("the placeholder fails")
        .at,
        None,
    );
}

#[test]
fn bare_global_resolves_scalars_dotted_paths_and_tables_and_rejects_non_json() {
    let empty = json!({});
    let globals = |segments: &[&str]| match segments {
        ["answer"] => Ok(GlobalLookup::Found(json!(42))),
        ["row", "a", "b"] => Ok(GlobalLookup::Found(json!(2))),
        ["row"] => Ok(GlobalLookup::Found(json!({ "a": 1 }))),
        ["f"] => Err(crate::error::make_lua_runtime_error(
            "global `f` is a function",
        )),
        _ => Ok(GlobalLookup::MissingGlobal),
    };
    for (prose, expected) in [
        ("the answer is {{answer}}", "the answer is 42"),
        ("cell {{row.a.b}}", "cell 2"),
        ("{{row}}", "{\"a\":1}"),
    ] {
        let out = substitute(
            prose,
            &STOCK_ARGS,
            None,
            &empty,
            &empty,
            &globals,
            "prompt",
            Some(PROSE_LINE),
        )
        .unwrap();
        assert_eq!(out, expected);
    }

    let e = substitute(
        "{{f}}",
        &STOCK_ARGS,
        None,
        &empty,
        &empty,
        &globals,
        "prompt",
        Some(PROSE_LINE),
    )
    .unwrap_err();
    assert_eq!(reason(&e), Some("serialize"));
    assert_eq!(
        e.message,
        "global 'f' in {{f}} is not JSON data [Serialize at byte 0]: global `f` is a function"
    );
    assert!(!e.prose.contains("is a function"));
}

#[test]
fn item_resolves_whole_and_dotted_paths_and_fails_on_nil_missing_or_null_fields() {
    let empty = json!({});
    let sub_item = |prose: &str, item: Option<&Value>| {
        substitute(
            prose,
            &STOCK_ARGS,
            item,
            &empty,
            &empty,
            &no_globals,
            "prompt",
            Some(PROSE_LINE),
        )
    };

    let scalar = json!("the angle");
    assert_eq!(
        sub_item("topic: {{item}}", Some(&scalar)).unwrap(),
        "topic: the angle"
    );
    assert_eq!(sub_item("{{item}}", Some(&Value::Null)).unwrap(), "null");

    let object = json!({
        "name": "Acme",
        "count": 4,
        "active": true,
        "user": { "name": "Ada", "roles": ["author", "reviewer"] },
        "none": null,
    });
    for (prose, expected) in [
        (
            "whole={{item}}",
            "whole={\"active\":true,\"count\":4,\"name\":\"Acme\",\"none\":null,\"user\":{\"name\":\"Ada\",\"roles\":[\"author\",\"reviewer\"]}}",
        ),
        (
            "{{item.name}}/{{item.count}}/{{item.active}}",
            "Acme/4/true",
        ),
        (
            "{{item.user.name}}:{{item.user.roles}}",
            "Ada:[\"author\",\"reviewer\"]",
        ),
    ] {
        assert_eq!(
            sub_item(prose, Some(&object)).unwrap(),
            expected,
            "{prose:?}"
        );
    }

    for (prose, item, expected_reason, expected_msg) in [
        (
            "{{item}}",
            None,
            "nil_item",
            "{{item}} is nil (no item is seeded into this section) [NilItem at byte 0]",
        ),
        (
            "{{item.name}}",
            None,
            "nil_item",
            "{{item.name}} is nil (no item is seeded into this section) [NilItem at byte 0]",
        ),
        (
            "{{item.missing}}",
            Some(&object),
            "missing_key",
            "missing {{item.missing}} [MissingKey at byte 0]",
        ),
        (
            "{{item.user.missing}}",
            Some(&object),
            "missing_key",
            "missing {{item.user.missing}} [MissingKey at byte 0]",
        ),
        (
            "{{item.name.sub}}",
            Some(&object),
            "missing_key",
            "missing {{item.name.sub}} [MissingKey at byte 0]",
        ),
        (
            "{{item.user.roles.0}}",
            Some(&object),
            "missing_key",
            "missing {{item.user.roles.0}} [MissingKey at byte 0]",
        ),
        (
            "{{item.none}}",
            Some(&object),
            "null_value",
            "{{item.none}} resolves to JSON null [NullValue at byte 0]",
        ),
        (
            "{{item.}}",
            None,
            "empty_segment",
            "empty path segment in {{item.}} [EmptySegment at byte 0]",
        ),
        (
            "{{item..x}}",
            Some(&object),
            "empty_segment",
            "empty path segment in {{item..x}} [EmptySegment at byte 0]",
        ),
    ] {
        let err = sub_item(prose, item).expect_err("expected item placeholder failure");
        assert_eq!(reason(&err), Some(expected_reason), "prose: {prose:?}");
        assert_eq!(err.message, expected_msg, "prose: {prose:?}");
    }

    for non_object in [
        json!("hello"),
        json!(42),
        json!(true),
        json!(["a", "b"]),
        Value::Null,
    ] {
        let err = sub_item("{{item.key}}", Some(&non_object))
            .expect_err("indexing a non-object item fails");
        assert_eq!(reason(&err), Some("missing_key"), "item: {non_object}");
        assert_eq!(
            err.message, "missing {{item.key}} [MissingKey at byte 0]",
            "item: {non_object}"
        );
    }
}
