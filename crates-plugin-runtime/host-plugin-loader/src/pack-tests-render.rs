//! Tests for RV_PACK_RENDER: what the loader lends a Plugin's render (the
//! section entry, the model as JSON text, and the offered tools), what it
//! makes of what the Plugin lists, and how each way a render can fail
//! reads. A Plugin that answers RV_ERR_UNSUPPORTED shows the model the
//! offered tools as they are.

use std::ffi::c_void;
use std::num::NonZeroU32;
use std::ptr;
use std::sync::{Arc, Mutex};

use runvil_plugin::{Pack, RenderContext};
use runvil_types::{Error, ErrorCode, ModelDescriptor, ModelId, ThinkingSupport, ToolDescriptor};
use serde_json::json;

use super::*;

type Lent = (String, String, Vec<ToolDescriptor>, bool, bool);

fn model() -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("test", "m").expect("a valid model id"),
        "The round's model",
        NonZeroU32::new(4096).expect("a non-zero context window"),
        ThinkingSupport::Never,
    )
    .with_provider("acme")
}

fn offered(pack: &Arc<dyn Pack>) -> Vec<ToolDescriptor> {
    pack.tools()
}

fn render(
    pack: &Arc<dyn Pack>,
    model: &ModelDescriptor,
    offered: Vec<ToolDescriptor>,
) -> Result<Vec<ToolDescriptor>, Error> {
    block_on(pack.render(RenderContext::new("0.1", model), offered))
}

fn add_two_tools(call: *mut RvCall) -> RvStatus {
    set_pack_run(call, instance(PACK_TAG));
    add_tool_data(
        call,
        &ToolDescriptor::new(
            "echo",
            "Echoes a text.",
            json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
        )
        .with_wire_name("Echo")
        .with_changes_files(true),
    );
    add_tool(call, "plain")
}

pack_fake!(
    keeping,
    {
        pub(super) static SEEN: Mutex<Option<super::Lent>> = Mutex::new(None);
    },
    new: |call| super::render::add_two_tools(call),
    step: |_call| RV_ERR_UNSUPPORTED,
    render: |call| {
        let args = render_args(call);
        let tools = offered_tools(call);
        if let Ok(mut seen) = SEEN.lock() {
            *seen = Some((
                text(args.entry),
                text(args.model),
                tools.clone(),
                args.offered.is_null(),
                contract_holds(call, RV_PACK_RENDER),
            ));
        }
        for tool in &tools {
            list_as_offered(call, tool);
        }
        RV_OK
    }
);

#[test]
fn a_render_is_lent_the_entry_the_model_as_sorted_json_and_the_tools_as_the_catalog_has_them() {
    let pack = made(keeping::entry);
    let shown = render(&pack, &model(), offered(&pack)).expect("the render succeeds");
    let (entry, model_text, tools, null, well_formed) = keeping::SEEN
        .lock()
        .expect("the lock holds")
        .take()
        .expect("the Plugin was asked to render");
    assert_eq!(entry, "0.1");
    assert_eq!(
        model_text,
        r#"{"context":4096,"description":"The round's model","name":"m","provider":"acme","server":"test","thinking":"never"}"#
    );
    assert_eq!(
        tools,
        [
            ToolDescriptor::new(
                "echo",
                "Echoes a text.",
                json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
            )
            .with_wire_name("Echo")
            .with_changes_files(true),
            ToolDescriptor::new(
                "plain",
                "A fake tool.",
                json!({ "type": "object", "properties": {} }),
            ),
        ]
    );
    assert!(!null);
    assert!(well_formed);
    assert_eq!(shown, offered(&pack));
    assert_eq!(keeping::DELETES.load(Ordering::SeqCst), 0);
    drop(pack);
    assert_eq!(keeping::DELETES.load(Ordering::SeqCst), 1);

    // Thinking modes without provider, and empty offered list (NULL pointer, 0 len).
    let pack = made(keeping::entry);
    for (mode, word) in [
        (ThinkingSupport::Never, "never"),
        (ThinkingSupport::Always, "always"),
        (ThinkingSupport::Switchable, "switchable"),
    ] {
        let model = ModelDescriptor::new(
            ModelId::new("local", "q").expect("a valid model id"),
            "A \"quoted\" model",
            NonZeroU32::new(8).expect("a non-zero context window"),
            mode,
        );
        let empty = render(&pack, &model, Vec::new()).expect("the render succeeds");
        assert!(empty.is_empty());
        let (_entry, model_text, tools, null, _) = keeping::SEEN
            .lock()
            .expect("the lock holds")
            .take()
            .expect("the Plugin was asked to render");
        assert!(null && tools.is_empty());
        assert_eq!(
            model_text,
            format!(
                r#"{{"context":8,"description":"A \"quoted\" model","name":"q","server":"local","thinking":"{word}"}}"#
            ),
            "{word}"
        );
    }

    let unannotated = ModelDescriptor::new(
        ModelId::new("local", "q").expect("a valid model id"),
        "Unannotated",
        None,
        None,
    );
    let empty = render(&pack, &unannotated, Vec::new()).expect("the render succeeds");
    assert!(empty.is_empty());
    let (_entry, model_text, _, _, _) = keeping::SEEN
        .lock()
        .expect("the lock holds")
        .take()
        .expect("the Plugin was asked to render");
    assert_eq!(
        model_text,
        r#"{"description":"Unannotated","name":"q","server":"local","thinking":"never"}"#
    );
}

#[test]
fn validation_and_render_bound_the_same_json_without_the_pack() {
    let mut tool = ToolDescriptor::new("big", "A tool.", json!({"x": "é"}))
        .with_structured_output(true)
        .with_survives_stop(true)
        .with_describes_tools(true)
        .with_model_only_call(true)
        .with_changes_files(true);
    let padding = RV_MAX_TOOL_JSON - serde_json::to_string(&tool).unwrap().len();
    tool.input_schema["x"] = json!(format!("é{}", "x".repeat(padding)));
    let expected = serde_json::to_string(&tool).unwrap();
    assert_eq!(expected.len(), RV_MAX_TOOL_JSON);
    let raw = expected.clone();
    let pack = made(script_render(
        move |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool_str(call, &raw)
        },
        move |call| {
            let args = render_args(call);
            assert_eq!(args.offered_len, 1);
            // SAFETY: the loader lends the one offered tool for this callback.
            let offered = unsafe { &*args.offered };
            assert_eq!(text(offered.json), expected);
            RV_ERR_UNSUPPORTED
        },
    ));
    let mut stamped = tool.with_pack("fake");
    assert_eq!(
        render(&pack, &model(), pack.tools()).unwrap(),
        [stamped.clone()]
    );
    stamped.description.push('!');
    assert_eq!(
        super::super::validate_tool(&stamped, &[], "duplicate"),
        Err("the tool's JSON is longer than 262144 bytes")
    );
    let err = render(&pack, &model(), vec![stamped]).unwrap_err();
    assert_eq!(
        err.message,
        "the tool big of the Pack fake exceeds the 262144-byte JSON limit for RV_PACK_RENDER"
    );
}

#[test]
fn a_render_may_rename_leave_out_list_model_only_tools_and_fallback_on_unsupported() {
    let pack = made(script_render(add_two_tools, |call| {
        let offered = offered_tools(call);
        for tool in offered.iter().filter(|tool| tool.name == "echo") {
            add_tool_data(
                call,
                &tool
                    .clone()
                    .with_wire_name("Look")
                    .with_description("Look at a text."),
            );
        }
        add_tool_data(
            call,
            &ToolDescriptor::new(
                "lite",
                "Edits with a patch.",
                json!({ "type": "object", "properties": { "patch": { "type": "string" } } }),
            )
            .with_changes_files(true),
        )
    }));
    let shown = render(&pack, &model(), offered(&pack)).expect("the render succeeds");
    let listed: Vec<(String, Option<&str>, &str, bool)> = shown
        .iter()
        .map(|tool| {
            (
                tool.qualified_name().into_owned(),
                tool.wire_name.as_deref(),
                tool.description.as_str(),
                tool.changes_files,
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            (
                "fake/echo".to_owned(),
                Some("Look"),
                "Look at a text.",
                true
            ),
            ("fake/lite".to_owned(), None, "Edits with a patch.", true),
        ]
    );
    assert_eq!(shown[0].input_schema, offered(&pack)[0].input_schema);
    assert_eq!(
        shown[1].input_schema,
        json!({ "type": "object", "properties": { "patch": { "type": "string" } } })
    );

    // Unsupported returns offered tools unchanged.
    let pack = made(good::entry);
    let tools = offered(&pack);
    assert_eq!(
        render(&pack, &model(), tools.clone()).expect("unsupported passes"),
        tools
    );

    // Scientific notation schema over 64 KiB round-trips cleanly within `RV_MAX_TOOL_JSON`.
    let pack = made(script_render(
        |call| {
            set_pack_run(call, instance(PACK_TAG));
            let schema = format!(
                r#"{{"a":1e15,"p":"{}"}}"#,
                "x".repeat(RV_MAX_TOOL_TEXT - 17)
            );
            assert_eq!(schema.len(), RV_MAX_TOOL_TEXT);
            let raw =
                format!(r#"{{"name":"big","description":"A fake tool.","input_schema":{schema}}}"#);
            add_tool_str(call, &raw)
        },
        |call| {
            for tool in &offered_tools(call) {
                list_as_offered(call, tool);
            }
            RV_OK
        },
    ));
    let tools = offered(&pack);
    assert_eq!(
        render(&pack, &model(), tools.clone()).expect("round-trips"),
        tools
    );
}

#[test]
fn render_refusals_odd_status_and_all_render_function_misuses_fail_with_expected_messages() {
    type ExtraRenderCase = (&'static str, &'static str, fn(*mut RvCall) -> RvStatus);
    // 1. Single refusal
    let pack = made(script_render(add_two_tools, |call| {
        refuse(call, "no tools for this model")
    }));
    let error = render(&pack, &model(), offered(&pack)).expect_err("the render is refused");
    assert_eq!(error.code, ErrorCode::ToolOther);
    assert_eq!(
        error.message,
        "the Plugin fake declined to render the Pack fake: no tools for this model"
    );

    // 2. Second refusal keeps first reason
    let pack = made(script_render(add_two_tools, |call| {
        refuse(call, "first");
        refuse(call, "second")
    }));
    let error = render(&pack, &model(), offered(&pack)).expect_err("the render is refused");
    assert_eq!(
        error.message,
        "the Plugin fake declined to render the Pack fake: first"
    );

    // 3. Odd status
    let pack = made(script_render(add_two_tools, |_call| ODD_STATUS));
    let error = render(&pack, &model(), offered(&pack)).expect_err("the render fails");
    assert_eq!(
        error.message,
        "the Plugin fake answered RV_PACK_RENDER for the Pack fake with status 77"
    );

    // 4. Shared `bad_tool_info_cases()` parity with RV_PACK_NEW
    let assert_render_misuse =
        |label: &str, detail: &str, f: Box<dyn FnMut(*mut RvCall) -> RvStatus>| {
            let pack = made(script_render(add_two_tools, f));
            let error = render(&pack, &model(), offered(&pack)).expect_err(label);
            assert_eq!(
                error.message,
                format!("the Plugin fake misused the render functions for the Pack fake: {detail}"),
                "{label}"
            );
            assert!(scripted_counts().3, "{label}");
        };

    for (label, bad_info, detail) in bad_tool_info_cases() {
        assert_render_misuse(
            label,
            detail,
            Box::new(move |call| add_fake_tool(call, &bad_info)),
        );
    }

    // 5. Render-specific pointer, ctx, duplicate, and refuse misuses
    let extra: &[ExtraRenderCase] = &[
        (
            "repeated tool name in render",
            "two tools of one render share a name",
            |call| {
                add_tool(call, "same");
                add_tool(call, "same")
            },
        ),
        (
            "wrong ctx",
            "a render function was handed a ctx other than the open RV_PACK_RENDER call's",
            |call| {
                let encoded = default_tool_json("lite");
                add_tool_as(call, instance(1), &tool_info_json(&encoded))
            },
        ),
        (
            "null tool info",
            "add_tool was handed a NULL info",
            |call| add_tool_as(call, ctx(call), ptr::null()),
        ),
        (
            "misaligned tool info",
            "add_tool was handed a misaligned info",
            |call| add_tool_as(call, ctx(call), ptr::without_provenance(1)),
        ),
        (
            "refusal reason over 1024 bytes",
            "the refusal reason is longer than 1024 bytes",
            |call| refuse(call, &"r".repeat(1025)),
        ),
        (
            "refusal reason not utf8",
            "the refusal reason is not UTF-8",
            |call| refuse_as(call, ctx(call), rv_str_bytes(&[0xff, 0xfe])),
        ),
        (
            "refusal reason null with nonzero len",
            "the refusal reason has a NULL pointer and a nonzero length",
            |call| {
                refuse_as(
                    call,
                    ctx(call),
                    RvStr {
                        ptr: ptr::null(),
                        len: 3,
                    },
                )
            },
        ),
    ];
    for &(label, detail, func) in extra {
        assert_render_misuse(label, detail, Box::new(func));
    }

    // 6. Stashed `render_ctx` called after `RV_PACK_RENDER` returns answers `RV_ERR_MISUSE`.
    let stashed_addr = Arc::new(Mutex::new(0_usize));
    let seen = Arc::clone(&stashed_addr);
    let pack = made(script_render(add_two_tools, move |call| {
        *seen.lock().expect("lock") = ctx(call).addr();
        RV_OK
    }));
    render(&pack, &model(), offered(&pack)).expect("render succeeds");
    let stashed = ptr::without_provenance_mut::<c_void>(*stashed_addr.lock().expect("lock"));
    let late_json = default_tool_json("late");
    let tool = tool_info_json(&late_json);
    // SAFETY: `add_tool` checks the open session before reading `stashed`.
    let status = unsafe { crate::pack::add_tool::<RV_PACK_RENDER>(stashed, &raw const tool) };
    assert_eq!(status, RV_ERR_MISUSE);
}
