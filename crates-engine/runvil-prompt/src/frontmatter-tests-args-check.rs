//! Tests for the check of a caller's arguments against the `args`
//! declaration: the object a run holds, with each default filled, and each
//! refusal with its message, prose, facts, and no location, for arguments
//! given as text and as a JSON value.

use std::collections::BTreeMap;

use runvil_types::Error;
use serde_json::Value as Json;

use super::*;
use crate::Prompt;
use crate::detail::{accept_args, accept_args_value};

/// A required string, an integer with a default, and a string with an
/// `enum`.
const SEARCH: &str = "
    args:
      type: object
      properties:
        query: { type: string, description: What to search for }
        limit: { type: integer, default: 3 }
        depth: { type: string, enum: [quick, full] }
      required: [query]
";

/// A nested object, a list of strings, a list of objects, and a list of
/// lists, none of them required.
const NESTED: &str = "
    args:
      type: object
      properties:
        opts:
          type: object
          properties:
            depth: { type: integer, default: 2 }
            mode: { type: string }
        focus: { type: array, items: { type: string } }
        people:
          type: array
          items:
            type: object
            properties:
              name: { type: string }
              role: { type: string, default: guest }
            required: [name]
        grid: { type: array, items: { type: array, items: { type: integer } } }
";

/// Valid argument payloads against [`SEARCH`] and the canonical JSON object each holds.
const SEARCH_HELD: &[(&str, &str)] = &[
    (r#"{"query":"papers"}"#, r#"{"limit":3,"query":"papers"}"#),
    (
        r#"{"query":"papers","limit":7,"depth":"full"}"#,
        r#"{"depth":"full","limit":7,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","depth":"quick"}"#,
        r#"{"depth":"quick","limit":3,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","depth":"full"}"#,
        r#"{"depth":"full","limit":3,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":5.0}"#,
        r#"{"limit":5,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":1e3}"#,
        r#"{"limit":1000,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":-2.0}"#,
        r#"{"limit":-2,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":-0.0}"#,
        r#"{"limit":0,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":5}"#,
        r#"{"limit":5,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":9223372036854775807}"#,
        r#"{"limit":9223372036854775807,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":-9223372036854775808}"#,
        r#"{"limit":-9223372036854775808,"query":"papers"}"#,
    ),
    (
        r#"{"query":"papers","limit":null,"depth":null}"#,
        r#"{"limit":3,"query":"papers"}"#,
    ),
];

/// Refused argument payloads against [`SEARCH`]: `(text, reason, name, message)`.
const SEARCH_REFUSALS: &[(&str, &str, &str, &str)] = &[
    ("{}", "required", "query", "argument `query` is required"),
    (
        r#"{"query":null}"#,
        "required",
        "query",
        "argument `query` is required, got null",
    ),
    (
        r#"{"query":"papers","n":2}"#,
        "undeclared",
        "n",
        "argument `n` is not declared; the declared arguments are `depth`, `limit`, `query`",
    ),
    (
        r#"{"query":"papers","n":null}"#,
        "undeclared",
        "n",
        "argument `n` is not declared; the declared arguments are `depth`, `limit`, `query`",
    ),
    (
        r#"{"query":"papers","depth":"slow"}"#,
        "enum",
        "depth",
        r#"argument `depth` must be one of "quick", "full", got "slow""#,
    ),
    (
        r#"{"query":"papers","depth":"Quick"}"#,
        "enum",
        "depth",
        r#"argument `depth` must be one of "quick", "full", got "Quick""#,
    ),
    (
        r#"{"query":"papers","depth":""}"#,
        "enum",
        "depth",
        r#"argument `depth` must be one of "quick", "full", got """#,
    ),
    (
        r#"{"query":"papers","limit":5.5}"#,
        "type",
        "limit",
        "argument `limit` must be an integer, got number",
    ),
    (
        r#"{"query":"papers","limit":1e-1}"#,
        "type",
        "limit",
        "argument `limit` must be an integer, got number",
    ),
    (
        r#"{"query":"papers","limit":-0.5}"#,
        "type",
        "limit",
        "argument `limit` must be an integer, got number",
    ),
    (
        r#"{"query":"papers","limit":18446744073709551615}"#,
        "type",
        "limit",
        "argument `limit` must be an integer that fits in 64 bits, got 18446744073709551615",
    ),
    (
        r#"{"query":"papers","limit":9223372036854775808}"#,
        "type",
        "limit",
        "argument `limit` must be an integer that fits in 64 bits, got 9223372036854775808",
    ),
    (
        r#"{"query":"papers","limit":1e300}"#,
        "type",
        "limit",
        "argument `limit` must be an integer that fits in 64 bits, got 1e+300",
    ),
    (
        r#"{"query":"papers","limit":-1e30}"#,
        "type",
        "limit",
        "argument `limit` must be an integer that fits in 64 bits, got -1e+30",
    ),
    (
        r#"{"query":"papers","limit":-9223372036854775809}"#,
        "type",
        "limit",
        "argument `limit` must be an integer that fits in 64 bits, got -9.223372036854776e+18",
    ),
    // Priority and sort-order rules:
    (
        r#"{"query":"papers","limit":"many","depth":"slow"}"#,
        "enum",
        "depth",
        r#"argument `depth` must be one of "quick", "full", got "slow""#,
    ),
    (
        r#"{"limit":"many"}"#,
        "type",
        "limit",
        "argument `limit` must be an integer, got string",
    ),
    (
        r#"{"n":1}"#,
        "required",
        "query",
        "argument `query` is required",
    ),
    (
        r#"{"a":1,"query":"papers","limit":"many"}"#,
        "type",
        "limit",
        "argument `limit` must be an integer, got string",
    ),
    (
        r#"{"query":"papers","zeta":1,"beta":2}"#,
        "undeclared",
        "beta",
        "argument `beta` is not declared; the declared arguments are `depth`, `limit`, `query`",
    ),
    (
        r#"{"query":"papers","depth":5}"#,
        "type",
        "depth",
        "argument `depth` must be a string, got integer",
    ),
];

/// Valid argument payloads against [`NESTED`] and the canonical JSON object each holds.
const NESTED_HELD: &[(&str, &str)] = &[
    ("{}", "{}"),
    (r#"{"opts":{}}"#, r#"{"opts":{"depth":2}}"#),
    (
        r#"{"opts":{"mode":"fast"}}"#,
        r#"{"opts":{"depth":2,"mode":"fast"}}"#,
    ),
    (
        r#"{"opts":{"depth":null,"mode":null}}"#,
        r#"{"opts":{"depth":2}}"#,
    ),
    (r#"{"opts":null,"focus":null}"#, "{}"),
    (
        r#"{"grid":[[1.0,2e0]],"opts":{"depth":3.0}}"#,
        r#"{"grid":[[1,2]],"opts":{"depth":3}}"#,
    ),
    (
        r#"{"people":[{"name":"ada"},{"name":"bob","role":"chair"},{"name":"cy"}]}"#,
        concat!(
            r#"{"people":[{"name":"ada","role":"guest"},{"name":"bob","role":"chair"},"#,
            r#"{"name":"cy","role":"guest"}]}"#,
        ),
    ),
];

/// Refused argument payloads against [`NESTED`]: `(text, reason, name, message)`.
const NESTED_REFUSALS: &[(&str, &str, &str, &str)] = &[
    (
        r#"{"people":[{"name":"ada"},{}]}"#,
        "required",
        "people[1].name",
        "argument `people[1].name` is required",
    ),
    (
        r#"{"people":[{"name":null}]}"#,
        "required",
        "people[0].name",
        "argument `people[0].name` is required, got null",
    ),
    (
        r#"{"opts":{"n":1}}"#,
        "undeclared",
        "opts.n",
        "argument `opts.n` is not declared; the declared fields of `opts` are `depth`, `mode`",
    ),
    (
        r#"{"people":[{"name":"ada","age":36}]}"#,
        "undeclared",
        "people[0].age",
        "argument `people[0].age` is not declared; the declared fields of `people[0]` are \
         `name`, `role`",
    ),
    (
        r#"{"opts":{"depth":"deep"}}"#,
        "type",
        "opts.depth",
        "argument `opts.depth` must be an integer, got string",
    ),
    (
        r#"{"focus":[5]}"#,
        "type",
        "focus[0]",
        "argument `focus[0]` must be a string, got integer",
    ),
    (
        r#"{"focus":["a",5]}"#,
        "type",
        "focus[1]",
        "argument `focus[1]` must be a string, got integer",
    ),
    (
        r#"{"people":[{"name":"ada"},{"name":7}]}"#,
        "type",
        "people[1].name",
        "argument `people[1].name` must be a string, got integer",
    ),
    (
        r#"{"grid":[[1,2],[3,"x"]]}"#,
        "type",
        "grid[1][1]",
        "argument `grid[1][1]` must be an integer, got string",
    ),
    (
        r#"{"focus":["a",null]}"#,
        "type",
        "focus[1]",
        "argument `focus[1]` must be a string, got null",
    ),
    (
        r#"{"people":[null]}"#,
        "type",
        "people[0]",
        "argument `people[0]` must be an object, got null",
    ),
    (
        r#"{"grid":[[1,null]]}"#,
        "type",
        "grid[0][1]",
        "argument `grid[0][1]` must be an integer, got null",
    ),
    (
        r#"{"grid":[null]}"#,
        "type",
        "grid[0]",
        "argument `grid[0]` must be an array, got null",
    ),
    (
        r#"{"people":"all","opts":{"n":1}}"#,
        "undeclared",
        "opts.n",
        "argument `opts.n` is not declared; the declared fields of `opts` are `depth`, `mode`",
    ),
    (
        r#"{"focus":["a",1,2]}"#,
        "type",
        "focus[1]",
        "argument `focus[1]` must be a string, got integer",
    ),
];

/// The prompt `t` whose frontmatter ends with the YAML block `front`.
#[track_caller]
fn declaring(front: &str) -> Prompt {
    parse_ok(&block_prompt(front))
}

/// The object a run of `prompt` holds for the arguments `text`.
#[track_caller]
fn accepted(prompt: &Prompt, text: &str) -> Json {
    match accept_args(prompt, text) {
        Ok(args) => args,
        Err(error) => panic!("expected `{text}` to pass, got {error:?}"),
    }
}

/// The failure of the arguments `text` for a run of `prompt`.
#[track_caller]
fn refused(prompt: &Prompt, text: &str) -> Error {
    match accept_args(prompt, text) {
        Ok(args) => panic!("expected `{text}` to be refused, got {args}"),
        Err(error) => error,
    }
}

/// Asserts that a run of `prompt` holds `held`, as compact JSON text, for
/// the arguments `text`, and that `accept_args_value` agrees on the parsed
/// JSON value.
#[track_caller]
fn assert_held(prompt: &Prompt, text: &str, held: &str) {
    let args = accepted(prompt, text);
    assert_eq!(args.to_string(), held, "{text}");
    let value: Json = serde_json::from_str(text).expect("the text is JSON");
    assert_eq!(accept_args_value(prompt, value), Ok(args), "{text}");
}

/// Asserts that `prompt` refuses the arguments `text` about the argument
/// `name`: an `ArgsInvalid` failure with `message`, the `Reason` fact
/// `reason`, the `Name` fact `name`, no location, and the prose that is
/// the message and then the code's default, and that `accept_args_value`
/// produces the same failure.
#[track_caller]
fn assert_refusal(prompt: &Prompt, text: &str, reason: &str, name: &str, message: &str) {
    let error = refused(prompt, text);
    let value: Json = serde_json::from_str(text).expect("the text is JSON");
    assert_eq!(
        accept_args_value(prompt, value),
        Err(error.clone()),
        "{text}"
    );
    assert_eq!(error.code, ErrorCode::ArgsInvalid, "{text}");
    assert_eq!(error.message, message, "{text}");
    assert_eq!(
        error.prose,
        format!("{message}. {}", ErrorCode::ArgsInvalid.prose()),
        "{text}"
    );
    assert_eq!(
        error.facts,
        BTreeMap::from([
            (ErrorFact::Reason, reason.into()),
            (ErrorFact::Name, name.into())
        ]),
        "{text}"
    );
    assert_eq!(error.at, None, "{text}");
}

#[test]
fn text_that_is_not_json_is_refused_with_the_json_parsers_cause() {
    let prompt = declaring(SEARCH);
    for text in ["papers", "", r#"{"query":"#, r#"{"query":"papers"} x"#] {
        let cause = serde_json::from_str::<Json>(text)
            .expect_err("the text is not JSON")
            .to_string();
        let error = refused(&prompt, text);
        assert_eq!(error.code, ErrorCode::ArgsInvalid, "{text}");
        assert_eq!(
            error.message,
            format!("the arguments are not valid JSON: {cause}"),
            "{text}"
        );
        // The parser's cause joins the message alone, so the prose holds
        // the message's own words and then the code's default.
        assert_eq!(
            error.prose,
            format!(
                "the arguments are not valid JSON. {}",
                ErrorCode::ArgsInvalid.prose()
            ),
            "{text}"
        );
        assert_eq!(
            error.facts,
            BTreeMap::from([(ErrorFact::Reason, "not_json".into())]),
            "no argument is named: {text}"
        );
        assert_eq!(error.at, None, "{text}");
    }
}

#[test]
fn json_that_is_not_an_object_is_refused_naming_its_kind() {
    let prompt = declaring(SEARCH);
    for (text, kind) in [
        ("5", "integer"),
        ("5.5", "number"),
        (r#""x""#, "string"),
        ("[1]", "array"),
        ("true", "boolean"),
        ("null", "null"),
    ] {
        let message = format!("the arguments must be a JSON object, got {kind}");
        let error = refused(&prompt, text);
        let value: Json = serde_json::from_str(text).expect("the text is JSON");
        assert_eq!(
            accept_args_value(&prompt, value),
            Err(error.clone()),
            "{text}"
        );
        assert_eq!(error.code, ErrorCode::ArgsInvalid, "{text}");
        assert_eq!(error.message, message, "{text}");
        assert_eq!(
            error.prose,
            format!("{message}. {}", ErrorCode::ArgsInvalid.prose()),
            "{text}"
        );
        assert_eq!(
            error.facts,
            BTreeMap::from([(ErrorFact::Reason, "not_an_object".into())]),
            "no argument is named: {text}"
        );
        assert_eq!(error.at, None, "{text}");
    }
}

#[test]
fn each_type_takes_its_own_json_kind_and_refuses_every_other() {
    // Each JSON value, with the kind a refusal names it by.
    let values = [
        (r#""x""#, "string"),
        ("true", "boolean"),
        ("5", "integer"),
        ("5.5", "number"),
        ("[]", "array"),
        ("{}", "object"),
    ];
    // Each type's node, what a refusal says a value must be, and the kinds
    // the type takes.
    let types: [(&str, &str, &[&str]); 6] = [
        ("{ type: string }", "a string", &["string"]),
        ("{ type: boolean }", "a boolean", &["boolean"]),
        ("{ type: integer }", "an integer", &["integer"]),
        ("{ type: number }", "a number", &["integer", "number"]),
        (
            "{ type: array, items: { type: string } }",
            "an array",
            &["array"],
        ),
        ("{ type: object }", "an object", &["object"]),
    ];
    for (node, expected, taken) in types {
        let prompt = declaring(&format!(
            "args: {{ type: object, properties: {{ value: {node} }} }}"
        ));
        for (value, kind) in values {
            let text = format!(r#"{{"value":{value}}}"#);
            if taken.contains(&kind) {
                assert_held(&prompt, &text, &text);
            } else {
                assert_refusal(
                    &prompt,
                    &text,
                    "type",
                    "value",
                    &format!("argument `value` must be {expected}, got {kind}"),
                );
            }
        }
    }
}

#[test]
fn search_declaration_fills_defaults_coerces_whole_integers_and_orders_refusals() {
    let prompt = declaring(SEARCH);
    for &(text, held) in SEARCH_HELD {
        assert_held(&prompt, text, held);
    }
    for &(text, reason, name, message) in SEARCH_REFUSALS {
        assert_refusal(&prompt, text, reason, name, message);
    }
}

#[test]
fn nested_declaration_fills_defaults_and_names_refusals_by_path() {
    let prompt = declaring(NESTED);
    for &(text, held) in NESTED_HELD {
        assert_held(&prompt, text, held);
    }
    for &(text, reason, name, message) in NESTED_REFUSALS {
        assert_refusal(&prompt, text, reason, name, message);
    }
}

#[test]
fn a_required_field_with_a_default_takes_it_when_left_out_and_refuses_a_null() {
    let prompt = declaring(
        "
        args:
          type: object
          properties:
            limit: { type: integer, default: 3 }
          required: [limit]
        ",
    );
    assert_held(&prompt, "{}", r#"{"limit":3}"#);
    assert_held(&prompt, r#"{"limit":7}"#, r#"{"limit":7}"#);
    assert_refusal(
        &prompt,
        r#"{"limit":null}"#,
        "required",
        "limit",
        "argument `limit` is required, got null",
    );
}

#[test]
fn an_optional_limit_in_the_args_guide_treats_null_like_omission() {
    let prompt = declaring(
        "
        args:
          type: object
          properties:
            links:
              type: array
              items: { type: string }
            limit: { type: integer, default: 2 }
          required: [links]
        ",
    );
    let held = r#"{"limit":2,"links":["a"]}"#;
    assert_held(&prompt, r#"{"links":["a"]}"#, held);
    assert_held(&prompt, r#"{"links":["a"],"limit":null}"#, held);
    assert_refusal(
        &prompt,
        r#"{"links":null}"#,
        "required",
        "links",
        "argument `links` is required, got null",
    );
}

#[test]
fn an_undeclared_field_is_refused_by_a_declaration_with_no_fields() {
    let prompt = declaring("args: { type: object }");
    assert_held(&prompt, "{}", "{}");
    assert_refusal(
        &prompt,
        r#"{"n":2}"#,
        "undeclared",
        "n",
        "argument `n` is not declared; the prompt declares no arguments",
    );
    let bare = declaring("args: { type: object, properties: { opts: { type: object } } }");
    assert_refusal(
        &bare,
        r#"{"opts":{"n":1}}"#,
        "undeclared",
        "opts.n",
        "argument `opts.n` is not declared; `opts` declares no fields",
    );
}

#[test]
fn an_open_object_keeps_the_fields_it_does_not_declare_a_null_among_them() {
    let prompt = declaring(
        "
        args:
          type: object
          additionalProperties: true
          properties:
            query: { type: string }
            extras:
              type: object
              additionalProperties: true
              properties:
                kept: { type: string, default: all }
        ",
    );
    assert_held(
        &prompt,
        r#"{"query":"papers","note":null,"extras":{"n":1,"gone":null}}"#,
        r#"{"extras":{"gone":null,"kept":"all","n":1},"note":null,"query":"papers"}"#,
    );
    // The value of such a field is kept whole, a null inside it included.
    let nested = r#"{"tags":["a",null,{"x":null}]}"#;
    assert_held(&prompt, nested, nested);
    // A null for a field the open object declares still counts as the
    // field left out.
    assert_held(
        &prompt,
        r#"{"extras":{"kept":null,"gone":null}}"#,
        r#"{"extras":{"gone":null,"kept":"all"}}"#,
    );
    // An open object checks the fields it declares.
    assert_refusal(
        &prompt,
        r#"{"query":5,"note":1}"#,
        "type",
        "query",
        "argument `query` must be a string, got integer",
    );
    assert_refusal(
        &prompt,
        r#"{"extras":{"kept":5,"n":1}}"#,
        "type",
        "extras.kept",
        "argument `extras.kept` must be a string, got integer",
    );
}

#[test]
fn enum_messages_preserve_declaration_order_and_debug_escaping() {
    let prompt = declaring(
        r#"
        args:
          type: object
          properties:
            label: { type: string, enum: ['z, z', 'α"β', "line\nbreak"] }
            n: { type: integer, enum: [10, -2, 0] }
    "#,
    );
    assert_refusal(
        &prompt,
        r#"{"label":"none"}"#,
        "enum",
        "label",
        r#"argument `label` must be one of "z, z", "α\"β", "line\nbreak", got "none""#,
    );
    assert_refusal(
        &prompt,
        r#"{"n":4.0}"#,
        "enum",
        "n",
        "argument `n` must be one of 10, -2, 0, got 4",
    );
}

#[test]
fn a_refused_long_string_is_cut_after_40_characters() {
    let prompt = declaring(SEARCH);
    let forty = "0123456789".repeat(4);
    let accented = "\u{e9}".repeat(40);
    for (sent, shown) in [
        // A string of 40 characters is shown whole.
        (forty.clone(), forty.clone()),
        // A longer one is cut after its first 40 characters, which count
        // as characters, not as bytes.
        (format!("{forty}x"), format!("{forty}...")),
        (format!("{forty} and far more"), format!("{forty}...")),
        (format!("{accented}\u{e9}"), format!("{accented}...")),
    ] {
        assert_refusal(
            &prompt,
            &format!(r#"{{"query":"papers","depth":"{sent}"}}"#),
            "enum",
            "depth",
            &format!(r#"argument `depth` must be one of "quick", "full", got "{shown}""#),
        );
    }
}

#[test]
fn an_integer_enum_takes_only_the_values_it_lists() {
    let prompt = declaring(
        "args: { type: object, properties: { level: { type: integer, enum: [1, 2, 3] } } }",
    );
    assert_held(&prompt, r#"{"level":2}"#, r#"{"level":2}"#);
    // A whole number is the integer it equals.
    assert_held(&prompt, r#"{"level":2.0}"#, r#"{"level":2}"#);
    for (sent, shown) in [("5", "5"), ("5.0", "5"), ("-1", "-1")] {
        assert_refusal(
            &prompt,
            &format!(r#"{{"level":{sent}}}"#),
            "enum",
            "level",
            &format!("argument `level` must be one of 1, 2, 3, got {shown}"),
        );
    }
}

#[test]
fn a_number_field_takes_any_number_and_keeps_it_as_sent() {
    let prompt = declaring("args: { type: object, properties: { ratio: { type: number } } }");
    for sent in [
        "5",
        "5.0",
        "-0.5",
        "1e300",
        "18446744073709551615",
        "-9223372036854775808",
    ] {
        let text = format!(r#"{{"ratio":{sent}}}"#);
        let parsed: Json = serde_json::from_str(&text).expect("the arguments are JSON");
        // JSON values compare an integer and a number with a fraction or
        // an exponent as different, so each stays what the caller sent.
        assert_eq!(accepted(&prompt, &text), parsed, "{text}");
    }
    assert_held(&prompt, r#"{"ratio":5}"#, r#"{"ratio":5}"#);
    assert_held(&prompt, r#"{"ratio":5.0}"#, r#"{"ratio":5.0}"#);
}

#[test]
fn an_object_default_arrives_with_the_defaults_of_its_own_fields() {
    let prompt = declaring(
        "
        args:
          type: object
          properties:
            page:
              type: object
              properties:
                size: { type: integer, default: 20 }
                sort: { type: string }
              default: { sort: date }
        ",
    );
    assert_held(&prompt, "{}", r#"{"page":{"size":20,"sort":"date"}}"#);
    // An object the caller sent stands in place of the whole default, and
    // its own missing fields are filled.
    assert_held(&prompt, r#"{"page":{}}"#, r#"{"page":{"size":20}}"#);
}

#[test]
fn an_empty_object_passes_a_declaration_with_no_required_field() {
    let prompt = declaring(
        "
        args:
          type: object
          properties:
            limit: { type: integer, default: 3 }
            depth: { type: string }
        ",
    );
    assert_held(&prompt, "{}", r#"{"limit":3}"#);
}

#[test]
fn the_default_declaration_takes_an_empty_object_or_a_text() {
    let prompt = parse_ok(&prompt("", &[]));
    assert_held(&prompt, "{}", "{}");
    assert_held(&prompt, r#"{"text":"hello"}"#, r#"{"text":"hello"}"#);
    assert_held(&prompt, r#"{"text":null}"#, "{}");
    assert_refusal(
        &prompt,
        r#"{"text":5}"#,
        "type",
        "text",
        "argument `text` must be a string, got integer",
    );
    assert_refusal(
        &prompt,
        r#"{"query":"papers"}"#,
        "undeclared",
        "query",
        "argument `query` is not declared; the declared arguments are `text`",
    );
}
