//! Unit tests for the in-tree JSON Schema argument validator.

use serde_json::{Value, json};

use super::{additional_keys, validate_arguments};

#[test]
fn only_reported_failures_render_their_reasons() {
    struct Count<'a>(&'a std::cell::Cell<usize>);
    impl std::fmt::Display for Count<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.set(self.0.get() + 1);
            f.write_str("reason")
        }
    }
    let calls = std::cell::Cell::new(0);
    let mut probe = super::Errors::probe();
    probe.push("s", format_args!("{}", Count(&calls)));
    assert!(probe.is_full());
    assert_eq!(calls.get(), 0);
    let mut report = super::Errors::default();
    for _ in 0..=super::MAX_ERRORS {
        report.push("s", format_args!("{}", Count(&calls)));
    }
    assert_eq!(calls.get(), super::MAX_ERRORS);
    assert!(report.truncated);
    assert!(report.items.iter().all(|s| s == "field 's': reason"));
}

#[test]
fn a_failed_length_probe_keeps_the_same_verdict_as_a_complete_report() {
    let schema = json!({"minLength": 2, "pattern": "^a$"});
    let short = json!("é");
    assert_eq!(
        validate_arguments(&schema, &short),
        Err("length must be at least 2, got 1; does not match pattern \"^a$\"".to_owned())
    );
    assert!(!super::accepts_branch(&schema, &short, 0));
    assert!(validate_arguments(&json!({"oneOf": [schema, true]}), &short).is_ok());
}

#[test]
fn type_lists_ignore_non_names_and_keep_declaration_order_on_refusal() {
    let value = json!(true);
    for names in [json!([]), json!([1, false]), json!(["null", 0, "boolean"])] {
        assert!(validate_arguments(&json!({"type": names}), &value).is_ok());
    }
    for (names, expected) in [
        (json!([0, "object"]), "object"),
        (json!(["null", {}, "array"]), "null or array"),
        (
            json!(["string", "number", null, "array", "string"]),
            "one of string, number, array, string",
        ),
    ] {
        let schema = json!({"type": names});
        assert_eq!(
            validate_arguments(&schema, &value),
            Err(format!("expected {expected}, got boolean"))
        );
        let mut probe = super::Errors::probe();
        super::validate_node(&schema, &value, "", 0, &mut probe);
        assert!(probe.is_full());
        assert_eq!(probe.items.capacity(), 0);
    }
}

#[test]
fn discarded_branches_keep_only_the_validation_decision() {
    let mut probe = super::Errors::probe();
    assert!(probe.is_empty());
    assert!(!probe.is_full());
    super::validate_node(
        &json!({"required": ["a", "b"]}),
        &json!({}),
        "",
        1,
        &mut probe,
    );
    assert!(!probe.is_empty());
    assert_eq!(probe.items.capacity(), 0);
    assert!(probe.is_full());
    for rule in ["anyOf", "oneOf"] {
        let schema = json!({ (rule): [false, {"type":"integer"}] });
        assert!(validate_arguments(&schema, &json!(7)).is_ok());
        assert!(validate_arguments(&schema, &json!(false)).is_err());
    }
}

#[test]
fn debug_escapes_fit_the_extra_key_preview_bound() {
    for c in char::MIN..=char::MAX {
        let mut escape = c.escape_debug();
        assert!(escape.len() <= 10);
        assert!(!escape.any(char::is_control));
    }
}

#[test]
fn untrusted_extra_key_has_a_bounded_single_line_diagnostic() {
    let name = format!("α\n\r\t{}END", "界".repeat(4096));
    let args = json!({ (name): false });
    for rule in [json!(false), json!({"type": "number"})] {
        let schema = json!({"additionalProperties": rule});
        let error = validate_arguments(&schema, &args).unwrap_err();
        assert!(!error.chars().any(char::is_control));
        assert!(error.starts_with(&format!("field 'α\\n\\r\\t{}...': ", "界".repeat(36))));
        assert!(!error.contains("END"));
    }
}

#[test]
fn primitive_types_and_union_types_match_and_reject_cleanly() {
    let schema = json!({
        "type": "object",
        "properties": {
            "s": { "type": "string" },
            "i": { "type": "integer" },
            "n": { "type": "number" },
            "b": { "type": "boolean" },
            "z": { "type": "null" },
            "a": { "type": "array" },
            "o": { "type": "object" },
            "u2": { "type": ["string", "null"] },
            "u3": { "type": ["string", "integer", "null"] }
        },
        "required": ["s", "i", "n", "b", "z", "a", "o", "u2", "u3"]
    });
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({
                "s": "ok",
                "i": 42,
                "n": 3.5,
                "b": true,
                "z": null,
                "a": [1, 2],
                "o": {},
                "u2": null,
                "u3": 7
            })
        ),
        Ok(())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({
                "s": true,
                "i": true,
                "n": false,
                "b": "true",
                "z": 0,
                "a": {},
                "o": [],
                "u2": 5,
                "u3": true
            })
        ),
        Err("field 'a': expected array, got object; \
             field 'b': expected boolean, got string; \
             field 'i': expected integer, got boolean; \
             field 'n': expected number, got boolean; \
             field 'o': expected object, got array; \
             field 's': expected string, got boolean; \
             field 'u2': expected string or null, got number; \
             field 'u3': expected one of string, integer, null, got boolean; \
             field 'z': expected null, got number"
            .to_owned())
    );
}

#[test]
fn integer_accepts_whole_finite_floats_in_i64_range_and_rejects_fractions_or_overflow() {
    let schema = json!({
        "type": "object",
        "properties": { "count": { "type": "integer" } },
        "required": ["count"]
    });
    assert_eq!(validate_arguments(&schema, &json!({ "count": 3 })), Ok(()));
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": 3.0 })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": -0.0 })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": i64::MIN })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": i64::MAX })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "count": -9_223_372_036_854_775_808.0_f64 })
        ),
        Ok(())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "count": 9_223_372_036_854_774_784.0_f64 })
        ),
        Ok(())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "count": 9_223_372_036_854_775_808.0_f64 })
        ),
        Err("field 'count': expected integer, got number".to_owned())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "count": -9_223_372_036_854_777_856.0_f64 })
        ),
        Err("field 'count': expected integer, got number".to_owned())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": 3.5 })),
        Err("field 'count': expected integer, got number".to_owned())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": u64::MAX })),
        Err("field 'count': expected integer, got number".to_owned())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": "3" })),
        Err("field 'count': expected integer, got string".to_owned())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "count": true })),
        Err("field 'count': expected integer, got boolean".to_owned())
    );
}

#[test]
fn nullable_true_permits_null_while_still_validating_non_null_values() {
    let schema = json!({
        "type": "object",
        "properties": {
            "note": { "type": "string", "minLength": 2, "nullable": true }
        }
    });
    assert_eq!(
        validate_arguments(&schema, &json!({ "note": null })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "note": "hi" })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "note": "x" })),
        Err("field 'note': length must be at least 2, got 1".to_owned())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "note": 9 })),
        Err("field 'note': expected string, got number".to_owned())
    );
}

#[test]
fn required_properties_and_additional_properties_are_checked_deterministically() {
    let closed = json!({
        "type": "object",
        "properties": {
            "beta": { "type": "string" },
            "alpha": { "type": "integer" }
        },
        "required": ["beta", "alpha"],
        "additionalProperties": false
    });
    assert_eq!(
        validate_arguments(&closed, &json!({ "zed": 1, "aardvark": 2 })),
        Err("field 'alpha': required; \
             field 'beta': required; \
             field 'aardvark': additional property is not allowed; \
             field 'zed': additional property is not allowed"
            .to_owned())
    );

    let open_default = json!({
        "type": "object",
        "properties": { "text": { "type": "string" } },
        "required": ["text"]
    });
    assert_eq!(
        validate_arguments(&open_default, &json!({ "text": "ok", "extra": 123 })),
        Ok(())
    );

    let typed_extra = json!({
        "type": "object",
        "properties": { "name": { "type": "string" } },
        "additionalProperties": { "type": "integer" }
    });
    assert_eq!(
        validate_arguments(&typed_extra, &json!({ "name": "ok", "k": 5 })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&typed_extra, &json!({ "name": "ok", "k": "bad" })),
        Err("field 'k': expected integer, got string".to_owned())
    );
}

#[test]
fn only_rules_that_check_extra_keys_build_a_sorted_list() {
    let value = json!({ "z": 1, "declared": 2, "a": 3 });
    let schema = json!({ "declared": {} });
    let map = value.as_object().expect("object fixture");
    let properties = schema.as_object();
    for rule in [json!(true), json!(null), json!("ignored")] {
        assert_eq!(additional_keys(&rule, map, properties).capacity(), 0);
    }
    for rule in [json!(false), json!({ "type": "integer" })] {
        assert_eq!(additional_keys(&rule, map, properties), ["a", "z"]);
    }
}

#[test]
fn enum_and_const_validate_without_dumping_huge_input_values() {
    let schema = json!({
        "type": "object",
        "properties": {
            "cluster": { "type": "string", "enum": ["A", "B"] },
            "version": { "const": 2 }
        },
        "required": ["cluster", "version"]
    });
    assert_eq!(
        validate_arguments(&schema, &json!({ "cluster": "A", "version": 2.0 })),
        Ok(())
    );
    let huge = "X".repeat(10_000);
    let err = validate_arguments(&schema, &json!({ "cluster": huge, "version": 3 }))
        .expect_err("invalid enum and const must fail");
    assert_eq!(
        err,
        "field 'cluster': must be one of \"A\", \"B\"; field 'version': must equal 2"
    );
    assert!(!err.contains("XXXX"), "raw input value must not be dumped");
}

#[test]
fn numeric_probes_skip_text_while_reports_keep_all_four_bound_failures() {
    let schema = json!({
        "minimum": 6, "exclusiveMinimum": 6,
        "maximum": 4, "exclusiveMaximum": 4
    });
    let value = json!(5);
    assert_eq!(
        validate_arguments(&schema, &value),
        Err("must be >= 6; must be > 6; must be <= 4; must be < 4".to_owned())
    );
    let mut probe = super::Errors::probe();
    super::validate_node(&schema, &value, "", 0, &mut probe);
    assert!(probe.is_full());
    assert_eq!(probe.items.capacity(), 0);
    assert!(validate_arguments(&json!({"anyOf": [schema, true]}), &value).is_ok());
}

#[test]
fn numeric_bounds_support_inclusive_exclusive_and_large_integers() {
    let schema = json!({
        "type": "object",
        "properties": {
            "a": { "type": "number", "minimum": 0, "maximum": 10 },
            "b": { "type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 10 },
            "c": { "type": "number", "minimum": 5, "exclusiveMinimum": true },
            "big": { "type": "integer", "maximum": 9_223_372_036_854_775_806_i64 }
        }
    });
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "a": 0, "b": 0.1, "c": 5.1, "big": 9_223_372_036_854_775_806_i64 })
        ),
        Ok(())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "a": 10.5, "b": 0, "c": 5, "big": i64::MAX })
        ),
        Err("field 'a': must be <= 10; \
             field 'b': must be > 0; \
             field 'big': must be <= 9223372036854775806; \
             field 'c': must be > 5"
            .to_owned())
    );
}

#[test]
fn string_bounds_count_unicode_scalars_and_handle_patterns_safely() {
    let schema = json!({
        "type": "object",
        "properties": {
            "label": { "type": "string", "minLength": 2, "maxLength": 3 },
            "code": { "type": "string", "pattern": "^[A-Z]{2}-[0-9]+$" },
            "broken": { "type": "string", "pattern": "[unclosed(" }
        }
    });
    // Two multibyte characters: 2 scalars, 4 UTF-8 bytes.
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "label": "éé", "code": "AB-12", "broken": "anything" })
        ),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "label": "é", "code": "ab-12" })),
        Err(
            "field 'code': does not match pattern \"^[A-Z]{2}-[0-9]+$\"; \
             field 'label': length must be at least 2, got 1"
                .to_owned()
        )
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "label": "éééé" })),
        Err("field 'label': length must be at most 3, got 4".to_owned())
    );
}

#[test]
fn array_paths_keep_the_parent_and_only_the_current_index() {
    let schema = json!({
        "properties": { "値": { "items": { "items": { "type": "integer" } } } }
    });
    let mut rows = vec![json!([]); 11];
    rows[9] = json!([0, false]);
    rows[10] = json!(["bad"]);
    assert_eq!(
        validate_arguments(&schema, &json!({"値": rows})),
        Err(
            "値[9][1]: expected integer, got boolean; 値[10][0]: expected integer, got string"
                .to_owned()
        )
    );

    let many = vec![false; 17];
    let expected = (0..16)
        .map(|i| format!("[{i}]: value is not allowed"))
        .collect::<Vec<_>>()
        .join("; ");
    assert_eq!(
        validate_arguments(&json!({"items": false}), &json!(many)),
        Err(expected)
    );
}

#[test]
fn array_bounds_and_nested_item_paths_format_clearly() {
    let schema = json!({
        "type": "object",
        "properties": {
            "items": {
                "type": "array",
                "minItems": 1,
                "maxItems": 2,
                "items": { "type": "string" }
            },
            "rows": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": { "id": { "type": "integer" } },
                    "required": ["id"]
                }
            }
        }
    });
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "items": ["a", "b"], "rows": [{ "id": 1 }] })
        ),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "items": [] })),
        Err("field 'items': must have at least 1 item, got 0".to_owned())
    );
    assert_eq!(
        validate_arguments(
            &schema,
            &json!({ "items": [42, "ok", "extra"], "rows": [{}, { "id": "bad" }] })
        ),
        Err("field 'items': must have at most 2 items, got 3; \
             items[0]: expected string, got number; \
             rows[0].id: required; \
             rows[1].id: expected integer, got string"
            .to_owned())
    );
}

#[test]
fn any_of_and_one_of_combinators_enforce_branch_counts() {
    let schema = json!({
        "type": "object",
        "properties": {
            "either": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "integer" }
                ]
            },
            "exclusive": {
                "oneOf": [
                    { "type": "integer", "minimum": 0 },
                    { "type": "integer", "maximum": 10 }
                ]
            }
        }
    });
    assert_eq!(
        validate_arguments(&schema, &json!({ "either": "ok", "exclusive": 20 })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "either": 7, "exclusive": -5 })),
        Ok(())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "either": true, "exclusive": 5 })),
        Err("field 'either': must match at least one schema in anyOf; \
             field 'exclusive': must match exactly one schema in oneOf, matched 2"
            .to_owned())
    );
    assert_eq!(
        validate_arguments(&schema, &json!({ "exclusive": "nope" })),
        Err("field 'exclusive': must match exactly one schema in oneOf, matched 0".to_owned())
    );
}

#[test]
fn nested_object_paths_and_depth_cap_are_enforced_safely() {
    let nested_schema = json!({
        "type": "object",
        "properties": {
            "user": {
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }
        },
        "required": ["user"]
    });
    assert_eq!(
        validate_arguments(&nested_schema, &json!({ "user": {} })),
        Err("field 'user.name': required".to_owned())
    );

    // Build a deeply nested schema and value past MAX_DEPTH (127).
    let mut deep_schema = json!({ "type": "string" });
    let mut deep_value = json!("leaf");
    for _ in 0..135 {
        deep_schema = json!({ "type": "object", "properties": { "a": deep_schema } });
        deep_value = json!({ "a": deep_value });
    }
    let err = validate_arguments(&deep_schema, &deep_value)
        .expect_err("nesting past MAX_DEPTH must fail cleanly");
    assert!(
        err.contains("exceeds maximum nesting depth of 127"),
        "unexpected error: {err}"
    );
}

#[test]
fn boolean_schemas_and_root_type_errors_work_without_prefix_noise() {
    assert_eq!(validate_arguments(&Value::Bool(true), &json!(123)), Ok(()));
    assert_eq!(
        validate_arguments(&Value::Bool(false), &json!(123)),
        Err("value is not allowed".to_owned())
    );
    assert_eq!(
        validate_arguments(&json!({ "type": "object" }), &json!("bad")),
        Err("expected object, got string".to_owned())
    );
}
