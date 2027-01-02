use serde_json::{Value, json};

use super::{normalize_roles, operation, operations};

const KEY: &str = "4da9023e-63dc-46e6-bf83-63d61aa1208a";

fn check(name: &str, args: &Value) -> Result<(), String> {
    operation(name).unwrap().validate(args.as_object().unwrap())
}

#[test]
fn discovery_lists_only_current_verbs_in_order() {
    let names: Vec<_> = operations().iter().map(|op| op.name).collect();
    assert_eq!(
        names,
        [
            "cancel",
            "check",
            "close",
            "describe",
            "doc",
            "export",
            "get-job",
            "get-workspace",
            "inspect",
            "models",
            "open",
            "replay",
            "run",
            "runs"
        ]
    );
    assert_eq!(operation("get-job").unwrap().tool_name(), "runvil_get_job");
    for name in ["get_job", "runvil_run", "step", "continue"] {
        assert!(operation(name).is_none());
    }
}

#[test]
fn effects_distinguish_discovery_execution_and_local_writes() {
    for op in operations() {
        let actual = (op.read_only, op.destructive, op.idempotent, op.open_world);
        let expected = match op.name {
            "models" => (true, false, true, true),
            "run" | "replay" => (false, true, false, true),
            "cancel" | "close" => (false, true, true, false),
            "open" => (false, false, false, false),
            "export" => (false, true, false, false),
            _ => (true, false, true, false),
        };
        assert_eq!(actual, expected, "{}", op.name);
    }
}

#[test]
fn schemas_are_closed_flat_and_match_the_declarations() {
    for op in operations() {
        let schema = op.input_schema();
        let encoded = schema.to_string();
        assert!(encoded.len() < 5_000, "{}", op.name);
        for keyword in ["$schema", "$defs", "$ref", "anyOf", "oneOf", "allOf"] {
            assert!(!encoded.contains(keyword), "{}: {keyword}", op.name);
        }
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), op.options.len(), "{}", op.name);
        let required = schema["required"].as_array().unwrap();
        for field in &op.options {
            assert!(!field.name.contains('-'));
            assert_eq!(required.contains(&json!(field.name)), field.required);
            let spec = &properties[field.name];
            assert_eq!(spec["description"], field.help);
            assert_eq!(spec.get("default"), field.default_value().as_ref());
            let error = check(op.name, &json!({ (field.name): null })).unwrap_err();
            assert!(error.contains(field.name));
        }
        assert!(op.option("no_keyring").is_none());
    }
}

#[test]
fn schemas_publish_bounds_choices_and_defaults() {
    let schema = |name| operation(name).unwrap().input_schema()["properties"].clone();
    for name in ["run", "replay", "get-job"] {
        let props = schema(name);
        let wait = &props["wait_seconds"];
        assert_eq!(wait["minimum"], 0);
        assert_eq!(wait["maximum"], 120);
        assert_eq!(wait["default"], if name == "get-job" { 0 } else { 25 });
        assert_eq!(props["retry_key"]["format"], "uuid");
        if name != "get-job" {
            assert_eq!(props["offline"]["default"], false);
            assert_eq!(props["input"]["type"], json!(["string", "object"]));
            assert_eq!(props["step"]["enum"], json!(["section", "effect"]));
            assert_eq!(props["timeout_seconds"]["minimum"], 1);
        }
    }
    assert_eq!(schema("models")["discover"]["default"], true);
    assert_eq!(schema("replay")["occurrence"]["default"], 1);
    assert_eq!(schema("inspect")["limit"]["default"], 50);
    assert_eq!(schema("inspect")["max_bytes"]["default"], 32_768);
}

#[test]
fn rejects_malformed_execution_controls_before_admission() {
    for name in ["run", "replay"] {
        for mut args in [
            json!({"offline":"false"}),
            json!({"offline":0}),
            json!({"offline":null}),
            json!({"step":false}),
            json!({"step":"next"}),
            json!({"step":"effect","stop_before":"A"}),
            json!({"stop_before":"A","stop_after":"B"}),
            json!({"task":"0"}),
            json!({"input":[]}),
            json!({"trace":"-"}),
            json!({"no_keyring":false}),
            json!({"wait_seconds":121}),
            json!({"wait_seconds":1.5}),
            json!({"timeout_seconds":0}),
            json!({"timeout_seconds":-1}),
            json!({"unknown":1}),
            json!({"roles":{"fast":false}}),
            json!({"roles":{"strong":" "}}),
            json!({"roles":{"1bad":"provider/model"}}),
            json!({"roles":{"bad/role":"provider/model"}}),
        ] {
            args["prompt"] = json!("x.md");
            args["journal"] = json!("j.db");
            if name == "replay" {
                args["run_id"] = json!(1);
            }
            assert!(check(name, &args).is_err(), "{name}: {args}");
        }
    }
}

#[test]
fn prompt_selection_and_input_are_shared() {
    for name in ["run", "check", "describe"] {
        for args in [
            json!({}),
            json!({"source":"s","prompt":"x.md"}),
            json!({"prompt":" "}),
            json!({"source":"s","workspace":"."}),
            json!({"source":"s","include_dirs":[]}),
            json!({"prompt":"x.md","workspace":".","workspace_id":"id"}),
            json!({"prompt":"x.md","include_dirs":["a",3]}),
            json!({"prompt":"x.md","workspace_id":"id","include_dirs":["a"]}),
        ] {
            assert!(check(name, &args).is_err(), "{name}: {args}");
        }
        check(name, &json!({"prompt":"x.md","workspace":"."})).unwrap();
        check(name, &json!({"prompt":"x.md","include_dirs":["lib"]})).unwrap();
        if name == "describe" {
            check(name, &json!({"source":"s"})).unwrap();
            check(name, &json!({"prompt":"x.md","workspace_id":"id"})).unwrap();
            assert!(check(name, &json!({"source":"s","input":""})).is_err());
        } else {
            check(name, &json!({"source":"s","input":""})).unwrap();
            check(
                name,
                &json!({"prompt":"x.md","workspace_id":"id","input":{"a":3}}),
            )
            .unwrap();
        }
    }
    assert!(check("check", &json!({"source":"s","offline":true})).is_err());
    check(
        "run",
        &json!({"source":"s","offline":true,"journal":":memory:","trace":"trace.jsonl"}),
    )
    .unwrap();
}

#[test]
fn role_arrays_match_the_tool_schema_and_preserve_canonical_retry_inputs() {
    for operation_name in ["run", "replay"] {
        let op = operation(operation_name).unwrap();
        let schema = op.input_schema();
        let roles = &schema["properties"]["roles"];
        let assignment = &roles["additionalProperties"];
        assert_eq!(assignment["type"], json!(["string", "object", "array"]));
        assert_eq!(assignment["items"], roles["properties"]["default"]);
        assert_eq!(assignment["items"]["type"], json!(["string", "object"]));

        let mut args = match operation_name {
            "run" => json!({"source":"s"}),
            _ => json!({"journal":"j.db","run_id":1}),
        };
        let validate = |args: &Value| op.validate_and_normalize_roles(args.as_object().unwrap());
        assert!(validate(&args).unwrap().is_empty());
        args["model"] = json!("missing/m");
        args["roles"] = json!({
            " Default ": " local/good ",
            " Clerks ": [" a/m ", {"model":"a/m","effort":"high"}],
            "one": ["a/m"], "empty": []
        });
        let normalized = validate(&args).unwrap();
        assert_eq!(
            normalized["default"].as_scalar().unwrap().model(),
            "local/good"
        );
        assert_eq!(
            json!(normalized),
            json!({
                "default": "local/good",
                "clerks": ["a/m", {"model":"a/m","effort":"high"}],
                "one": ["a/m"], "empty": []
            })
        );
    }
    let nested = json!({"clerks":["a/m",["a/m"]]});
    assert!(
        normalize_roles(nested.as_object().unwrap())
            .unwrap_err()
            .contains("clerks[2]")
    );
    assert!(normalize_roles(json!({"default":[]}).as_object().unwrap()).is_err());
}

#[test]
fn role_errors_precede_missing_arguments_and_selector_checks() {
    for name in ["run", "replay"] {
        for (roles, error) in [
            (json!([]), "roles must be a role-to-model object."),
            (json!({"default":[]}), "default requires a scalar model"),
            (
                json!({"fast":"a/m"," FAST ":"b/m"}),
                "Specify the fast role only once.",
            ),
        ] {
            let args = json!({"roles":roles});
            assert_eq!(check(name, &args).unwrap_err(), error);
            let normalized = operation(name)
                .unwrap()
                .validate_and_normalize_roles(args.as_object().unwrap());
            assert_eq!(normalized.unwrap_err(), error);
        }
    }
}

#[test]
fn role_normalization_rejects_ambiguous_bindings() {
    let roles = json!({
        " FAST ":" p/M ",
        " Writer_1 ": " p/W ",
        " Judge ": {"model": " p/J ", "effort": "high", "temperature": 0}
    });
    let normalized = normalize_roles(roles.as_object().unwrap()).unwrap();
    assert_eq!(normalized["fast"].as_scalar().unwrap().model(), "p/M");
    assert_eq!(normalized["writer_1"].as_scalar().unwrap().model(), "p/W");
    assert_eq!(normalized["judge"].as_scalar().unwrap().model(), "p/J");
    assert_eq!(
        normalized["judge"].as_scalar().unwrap().options().effort,
        Some(runvil_types::ThinkingEffort::from("high"))
    );
    let duplicate = json!({"fast":"p/m","Fast":"p/n"});
    assert!(normalize_roles(duplicate.as_object().unwrap()).is_err());
    for bad in ["", "1writer", "_writer", "bad/role", "bad role"] {
        let mut map = serde_json::Map::new();
        map.insert(bad.to_owned(), json!("p/m"));
        assert!(normalize_roles(&map).is_err(), "expected {bad:?} to fail");
    }
    for bad_val in [
        json!({"model": "  "}),
        json!({"effort": "high"}),
        json!({"model": "p/m", "extra": 1}),
        json!({"model": "p/m", "effort": "off"}),
        json!({"model": "p/m", "thinking": false, "thinking_budget": 1024}),
    ] {
        let mut map = serde_json::Map::new();
        map.insert("writer".to_owned(), bad_val.clone());
        assert!(normalize_roles(&map).is_err(), "expected {bad_val} to fail");
    }
}

#[test]
fn private_job_lookup_requires_one_handle() {
    check("get-job", &json!({"retry_key":KEY,"wait_seconds":120})).unwrap();
    check("get-job", &json!({"job_id":"opaque","wait_seconds":0})).unwrap();
    assert!(check("get-job", &json!({})).is_err());
    assert!(check("get-job", &json!({"job_id":"job","retry_key":KEY})).is_err());
    assert!(check("cancel", &json!({"retry_key":KEY})).is_err());
    for bad in [
        KEY.replace('-', ""),
        KEY.replace('a', "z"),
        KEY.replace('-', "0"),
    ] {
        let error = check("get-job", &json!({"retry_key":bad})).unwrap_err();
        assert!(error.contains("UUID"));
        assert!(!error.contains(&bad));
    }
}

#[test]
fn replay_separates_saved_cutoffs_from_live_stops() {
    check(
        "replay",
        &json!({"journal":"j","run_id":1,"until_record":0,"step":"section"}),
    )
    .unwrap();
    check(
        "replay",
        &json!({"journal":"j","run_id":1,"workspace_id":"id"}),
    )
    .unwrap();
    check(
        "replay",
        &json!({
            "journal":"j","run_id":1,"prompt":"edited.md","until_before":"A","until_task":"0",
            "occurrence":2,"step":"effect","task":"0.1","retry_key":KEY
        }),
    )
    .unwrap();
    for mut args in [
        json!({"until_before":"A","until_after":"B"}),
        json!({"until_task":"0"}),
        json!({"until_record":0,"occurrence":1}),
        json!({"until_after":"A","occurrence":0}),
        json!({"source":"s"}),
        json!({"include_dirs":["lib"]}),
        json!({"until_seq":0}),
    ] {
        args["journal"] = json!("j");
        args["run_id"] = json!(1);
        assert!(check("replay", &args).is_err(), "{args}");
    }
}

#[test]
fn inspect_combines_views_and_checks_windows() {
    check(
        "inspect",
        &json!({
            "journal":"j","run_id":1,"manifest":true,"rounds":true,"tail":3,"at":0,
            "task":"0","source":"flow.md","diff":2,"top":1,"read_store":"x","read_vfs":"y"
        }),
    )
    .unwrap();
    check(
        "inspect",
        &json!({"journal":"j","run_id":1,"events":true,"from_seq":0,"limit":200,"max_bytes":1}),
    )
    .unwrap();
    for mut args in [
        json!({"view":"events"}),
        json!({"tail":1,"details":false}),
        json!({"limit":201,"effects":true}),
        json!({"tail":0,"rounds":true}),
        json!({"limit":1,"tail":1,"rounds":true}),
        json!({"from_seq":0,"tail":1,"events":true}),
        json!({"sources":true,"source":"x"}),
        json!({"store":true,"read_store":"x"}),
        json!({"vfs":true,"read_vfs":"x"}),
        json!({"max_bytes":1}),
        json!({"dump_store":"d"}),
        json!({"diff":0}),
        json!({"top":0}),
    ] {
        args["journal"] = json!("j");
        args["run_id"] = json!(1);
        assert!(check("inspect", &args).is_err(), "{args}");
    }
}

#[test]
fn discovery_and_workspace_calls_are_typed() {
    check("models", &json!({"discover":false})).unwrap();
    check("open", &json!({"directory":"prompts"})).unwrap();
    check("doc", &json!({"topics":["replay","workspaces"]})).unwrap();
    assert!(check("models", &json!({"discover":false,"provider":"x"})).is_err());
    assert!(check("doc", &json!({"topics":["run"," "]})).is_err());
    assert!(check("open", &json!({})).is_err());
    for name in ["get-workspace", "close"] {
        check(name, &json!({"workspace_id":"id"})).unwrap();
        assert!(
            check(name, &json!({"workspace":"id"}))
                .unwrap_err()
                .contains("workspace_id")
        );
    }
}

#[test]
fn recorded_operations_require_a_disk_journal_and_valid_ids() {
    assert!(check("runs", &json!({})).is_err());
    for name in ["inspect", "export", "replay"] {
        let mut args = json!({});
        if name == "export" {
            args["directory"] = json!("out");
        }
        assert!(check(name, &args).unwrap_err().contains("journal"));
        args["journal"] = json!("j");
        assert!(check(name, &args).unwrap_err().contains("run_id"));
        args["run_id"] = json!(u64::MAX);
        assert!(check(name, &args).is_err());
        args["run_id"] = json!(i64::MAX);
        check(name, &args).unwrap();
        args["journal"] = json!(":memory:");
        assert!(check(name, &args).is_err());
    }
}
