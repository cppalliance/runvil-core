//! Tests for the crate's failure helpers: an `mlua` failure's text, a
//! refusal that crosses the `mlua` boundary as its typed value, and a tool
//! failure's message and code.
//!
//! Also where a failure crossing into a VM's Lua is placed and its author
//! prose: the prose's shape, the failure text it names, the file and the
//! call line a VM holds, the author's line on the running stack, and which
//! failures crossing into a VM's Lua get the prose. And the failures this
//! crate shares with the Engine: each one's text, its facts, and the table
//! kind and fields it renders.

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::Arc;

use mlua::{Function, Lua};
use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ErrorCode, ErrorFact, SourceSpan, place};
use runvil_vfs::VfsError;
use serde_json::Value;

use super::{
    QuotaResource, author_line, author_refusal, authored, authored_at, call_line, failure_text,
    make_context_exhausted_error, make_internal_at_error, make_internal_error,
    make_lua_compile_error, make_lua_error, make_lua_quota_error, make_lua_runtime_error,
    make_task_canceled_error, make_task_consumed_error, make_task_not_owned_error,
    make_tool_loop_exhausted_error, prompt_file, rendered, reworded, set_call_line,
    set_prompt_file, tool,
};
use crate::error_value::{ErrorField, ErrorKind, error_fields, error_kind};

/// The line `n`.
fn line(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("tests pass non-zero lines")
}

/// The string field `name` with `value`.
fn string(name: &str, value: &str) -> (String, ErrorField) {
    (name.to_owned(), ErrorField::String(value.to_owned()))
}

/// The task id `path` names.
fn task(path: &str) -> TaskId {
    path.parse().expect("the test task id parses")
}

#[test]
fn an_mlua_failure_is_a_lua_runtime_failure_with_its_text() {
    let error = make_lua_error(mlua::Error::RuntimeError("boom".to_owned()));
    assert_eq!(error, make_lua_runtime_error("runtime error: boom"));
    assert_eq!(error.prose, ErrorCode::LuaRuntime.prose());
}

#[test]
fn a_refusal_crosses_the_mlua_boundary_as_its_typed_failure() {
    let raised = author_refusal("a refused edit".to_owned());
    let expected = make_lua_runtime_error("a refused edit");
    assert_eq!(raised.downcast_ref::<Error>(), Some(&expected));
    let framed = mlua::Error::CallbackError {
        traceback: "stack traceback:".to_owned(),
        cause: Arc::new(raised),
    };
    assert_eq!(
        framed.downcast_ref::<Error>(),
        Some(&expected),
        "a callback frame keeps the typed failure"
    );
}

#[test]
fn a_tool_failure_keeps_the_tools_error_under_a_message_that_names_the_call() {
    let mut failure = Error::from_text(ErrorCode::ToolBackend, "the backend refused");
    failure.facts.insert(ErrorFact::Path, Value::from("a.md"));
    let error = tool(failure.clone());
    assert_eq!(error.code, ErrorCode::ToolBackend);
    assert_eq!(
        error.message,
        format!("tool call failure: {}", failure.prose)
    );
    assert_eq!(
        (&error.prose, &error.facts),
        (&failure.prose, &failure.facts)
    );
}

#[test]
fn a_tool_failure_outside_the_tool_codes_is_tool_other() {
    let foreign = crate::make_store_error(&VfsError::NotFound {
        path: "a.md".to_owned(),
    });
    assert_eq!(tool(foreign).code, ErrorCode::ToolOther);
}

#[test]
fn tool_preserves_causes_and_passes_canceled_and_internal_through_untouched() {
    let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset");
    let with_cause =
        Error::from_text(ErrorCode::ToolBackend, "the backend refused").with_cause(&io_err);
    let wrapped = tool(with_cause);
    assert_eq!(wrapped.code, ErrorCode::ToolBackend);
    assert_eq!(wrapped.prose, "the backend refused");
    assert!(
        wrapped.message.contains("connection reset"),
        "tool() must preserve Error::with_cause in message: {}",
        wrapped.message
    );

    let canceled = tool(Error::canceled());
    assert_eq!(
        canceled.code,
        ErrorCode::Canceled,
        "tool() must pass Canceled through untouched: {canceled:?}"
    );

    let internal = make_internal_error("unusable pack");
    let kept = tool(internal.clone());
    assert_eq!(
        kept, internal,
        "tool() must pass Internal through untouched"
    );
}

#[test]
fn author_prose_names_what_failed_and_the_line_becomes_the_location() {
    let located = authored_at(
        make_lua_runtime_error("the message"),
        "agents/a.md",
        Some(line(12)),
        Some("boom"),
    );
    assert_eq!(
        located.prose,
        format!("boom. {}", ErrorCode::LuaRuntime.prose())
    );
    assert_eq!(located.at, Some(SourceSpan::line("agents/a.md", line(12))));
    assert_eq!(located.message, "the message");
    let unlocated = authored_at(
        make_lua_runtime_error("the message"),
        "agents/a.md",
        None,
        Some("boom"),
    );
    assert_eq!(
        unlocated.prose, located.prose,
        "the prose never names a place"
    );
    assert_eq!(unlocated.at, None);
}

#[test]
fn the_failure_text_drops_the_positions_in_front_and_the_traceback() {
    assert_eq!(
        failure_text("[string \"line 3\"]:2: boom\nstack traceback:\n\t[C]: in ?"),
        "boom"
    );
    assert_eq!(
        failure_text("[string \"line 3\"]:2: [string \"line 9\"]:1: nested"),
        "nested"
    );
    assert_eq!(failure_text("a plain refusal"), "a plain refusal");
    assert_eq!(
        failure_text("[string \"line 3\"]: no line"),
        "[string \"line 3\"]: no line",
        "a marker with no line is no position"
    );
    assert_eq!(
        failure_text("[string \"line 3\"]:: empty line"),
        "[string \"line 3\"]:: empty line",
        "nor is a marker whose line has no digits"
    );
    assert_eq!(failure_text("a refusal\n"), "a refusal");
}

#[test]
fn every_address_that_ends_a_text_or_stands_before_a_traceback_is_taken_out() {
    let msvc_address = format!("{:0width$X}", 0xC2D0, width = 2 * size_of::<usize>());
    let msvc_table = format!("table: {msvc_address}");
    let widest = format!("table: 0x{}", "f".repeat(2 * size_of::<usize>()));
    let too_wide = format!("size: 0x{}", "f".repeat(2 * size_of::<usize>() + 1));
    for (text, msvc, expected) in [
        (
            "table: 0x55d0c0a1e2f0",
            false,
            Some("error object is a table value"),
        ),
        (
            "My Thing: 0x600003a1c0c0\nstack traceback:\n\t[C]: in ?",
            false,
            Some("error object is a My Thing value\nstack traceback:\n\t[C]: in ?"),
        ),
        (
            msvc_table.as_str(),
            true,
            Some("error object is a table value"),
        ),
        (
            "table: 000002A685E68F60",
            true,
            (size_of::<usize>() == 8).then_some("error object is a table value"),
        ),
        ("order id: 1234567890123456", true, None),
        (msvc_table.as_str(), false, None),
        ("table: 0x55d0c0a1e2f0", true, None),
        ("table: C2D0", true, None),
        // The null pointer of `json.null` as glibc and musl print it,
        // which is an address where that type name alone is in front.
        (
            "userdata: (nil)",
            false,
            Some("error object is a userdata value"),
        ),
        (
            "userdata: 0",
            false,
            Some("error object is a userdata value"),
        ),
        ("userdata: (nil)", true, None),
        ("userdata: 0", true, None),
        ("got: (nil)", false, None),
        ("got: 0", false, None),
        ("[string \"line 3\"]:2: userdata: (nil)", false, None),
        ("a userdata: 0", false, None),
        ("userdata count: 0", false, None),
        ("userdata: 10", false, None),
        // A name that is empty, or holds a `: ` or a line break, keeps
        // its text.
        (": 0x1f", false, Some(": (address)")),
        ("two\nlines: 0x1f", false, Some("two\nlines: (address)")),
        (
            "My: Thing: 0x600003a1c0c0",
            false,
            Some("My: Thing: (address)"),
        ),
        (
            "runtime error: Thing: 0x1f",
            false,
            Some("runtime error: Thing: (address)"),
        ),
        (
            "[string \"line 3\"]:2: size: 0x1f",
            false,
            Some("[string \"line 3\"]:2: size: (address)"),
        ),
        // A name that holds a heading: the address is past the first one.
        (
            "x\nstack traceback: y: 0x1f\nstack traceback:\n\t[C]: in ?",
            false,
            Some("x\nstack traceback: y: (address)\nstack traceback:\n\t[C]: in ?"),
        ),
        (
            "a: 0x1f\nstack traceback: 0x2e\nstack traceback:\n\t[C]: in ?",
            false,
            Some(
                "error object is a a value\nstack traceback: (address)\nstack traceback:\n\t[C]: in ?",
            ),
        ),
        (
            widest.as_str(),
            false,
            Some("error object is a table value"),
        ),
        // A number with more digits than a pointer has is no address.
        (too_wide.as_str(), false, None),
        ("size: 0x1F", false, None),
        ("size: 0x", false, None),
        ("size: 0x1f at the start", false, None),
        ("0x1f", false, None),
    ] {
        assert_eq!(
            reworded("", text, msvc).as_deref(),
            expected,
            "{text} with msvc {msvc}"
        );
    }
}

#[test]
fn unchanged_failures_keep_the_rendered_buffer_and_late_edits_keep_the_prefix() {
    let body = "δ".repeat(64 * 1024);
    for position in ["", "?:?: ", "crates-engine/runvil-lua/src/x.lua:9: "] {
        let input = format!("runtime error: {position}{body}\nstack traceback:\n\tend");
        let buffer = input.as_ptr();
        let output = super::render_text(input, true, false);
        assert_eq!(output.as_ptr(), buffer);
        assert_eq!(
            output,
            format!("runtime error: {body}\nstack traceback:\n\tend")
        );
    }
    let text =
        format!("runtime error: {body}\nstack traceback: value: 0x1a\nstack traceback:\n\tend");
    assert_eq!(
        super::render_text(text, true, false),
        format!(
            "runtime error: {body}\nstack traceback: value: (address)\nstack traceback:\n\tend"
        )
    );
}

#[test]
fn the_label_mlua_wrote_stays_and_the_same_words_of_the_author_are_a_name() {
    let raised = |text: &str| mlua::Error::RuntimeError(text.to_owned());
    let in_callback = mlua::Error::CallbackError {
        traceback: "stack traceback:\n\t[C]: in ?".to_owned(),
        cause: Arc::new(raised("My Thing: 0x600003a1c0c0")),
    };
    for (error, expected) in [
        (
            raised("My Thing: 0x600003a1c0c0"),
            "runtime error: error object is a My Thing value",
        ),
        (
            in_callback,
            "runtime error: error object is a My Thing value\nstack traceback:\n\t[C]: in ?\n",
        ),
        (
            raised("runtime error: Thing: 0x1f"),
            "runtime error: runtime error: Thing: (address)",
        ),
        (raised("0x1f"), "runtime error: 0x1f"),
        (
            raised("?:?: stack overflow"),
            "runtime error: stack overflow",
        ),
        (
            mlua::Error::external("runtime error: Thing: 0x1f"),
            "runtime error: Thing: (address)",
        ),
    ] {
        assert_eq!(rendered(&error, false), expected);
    }
}

#[test]
fn a_vm_names_the_file_it_was_given_or_prompt() {
    let lua = Lua::new();
    assert_eq!(prompt_file(&lua), "prompt");
    set_prompt_file(&lua, "agents/a.md");
    assert_eq!(prompt_file(&lua), "agents/a.md");
}

#[test]
fn the_call_line_is_the_latest_recorded_and_none_clears_it() {
    let lua = Lua::new();
    assert_eq!(call_line(&lua), None);
    set_call_line(&lua, Some(line(7)));
    assert_eq!(call_line(&lua), Some(line(7)));
    assert_eq!(prompt_file(&lua), "prompt", "a call line names no file");
    set_prompt_file(&lua, "agents/a.md");
    assert_eq!(call_line(&lua), Some(line(7)), "naming the file keeps it");
    set_call_line(&lua, None);
    assert_eq!(call_line(&lua), None);
    assert_eq!(prompt_file(&lua), "agents/a.md");
}

#[test]
fn the_author_line_is_the_innermost_prompt_block_frames() {
    let lua = Lua::new();
    let probe = lua
        .create_function(|lua, ()| Ok(author_line(lua).map(NonZeroU32::get)))
        .expect("the probe builds");
    lua.globals()
        .set("probe", probe)
        .expect("the probe installs");
    let helper: Function = lua
        .load("return function() return probe() end")
        .set_name("@helper.lua")
        .eval()
        .expect("the helper builds");
    lua.globals()
        .set("helper", helper)
        .expect("the helper installs");
    let (direct, through_helper, nested): (u32, u32, u32) = lua
        .load("local x = 1\nreturn probe(), helper(), (function()\n  return probe()\nend)()")
        .set_name("line 40")
        .eval()
        .expect("the block runs");
    assert_eq!(
        (direct, through_helper, nested),
        (41, 41, 42),
        "a frame of another chunk is skipped, and a nested function reports its own line"
    );
    let unnamed: Option<u32> = lua
        .load("return probe()")
        .set_name("probe")
        .eval()
        .expect("the probe chunk runs");
    assert_eq!(unnamed, None, "a chunk that is no prompt block has no line");
    assert_eq!(author_line(&lua), None, "no Lua frame runs outside a call");
}

#[test]
fn a_failure_crossing_into_lua_is_placed_and_gets_author_prose_when_the_prompts_lua_caused_it() {
    let lua = Lua::new();
    set_prompt_file(&lua, "agents/a.md");
    set_call_line(&lua, Some(line(9)));
    let call = Some(SourceSpan::line("agents/a.md", line(9)));
    let refusal = authored(&lua, make_lua_runtime_error("messages must not be empty"));
    assert_eq!(
        refusal.prose,
        format!(
            "messages must not be empty. {}",
            ErrorCode::LuaRuntime.prose()
        )
    );
    assert_eq!(
        refusal.at, call,
        "outside any Lua call, the call line places it"
    );
    assert_eq!(refusal.message, "messages must not be empty");
    let task: TaskId = "0.1".parse().expect("the test task id parses");
    assert_eq!(
        authored(&lua, make_task_not_owned_error(&task)).prose,
        format!(
            "task `0.1` is not a task this chain owns. {}",
            ErrorCode::TaskNotOwned.prose()
        )
    );
    let exhausted = authored(&lua, make_tool_loop_exhausted_error());
    assert_eq!(
        exhausted.prose,
        make_tool_loop_exhausted_error().prose,
        "a tool failure keeps its remedy prose"
    );
    assert_eq!(exhausted.at, call, "and is placed all the same");
    let fault = make_internal_error("a test invariant broke");
    assert_eq!(
        authored(&lua, fault.clone()),
        fault,
        "an internal failure keeps its Rust location"
    );
    assert_eq!(fault.prose, ErrorCode::Internal.prose());
}

#[test]
fn an_authored_failure_placed_before_it_crosses_keeps_its_place_and_gets_author_prose() {
    let lua = Lua::new();
    set_prompt_file(&lua, "agents/a.md");
    set_call_line(&lua, Some(line(9)));
    let placed = place(make_lua_runtime_error("boom"), "agents/a.md", Some(line(4)));
    assert_eq!(placed.prose, ErrorCode::LuaRuntime.prose());
    let crossed = authored(&lua, placed);
    assert_eq!(
        crossed.at,
        Some(SourceSpan::line("agents/a.md", line(4))),
        "the first placement wins"
    );
    assert_eq!(
        crossed.prose,
        format!("boom. {}", ErrorCode::LuaRuntime.prose())
    );
    assert_eq!(
        authored(&lua, crossed.clone()),
        crossed,
        "crossing again changes nothing"
    );
}

#[test]
fn a_failure_crossing_inside_a_callback_is_placed_on_the_author_frames_line() {
    let lua = Lua::new();
    set_call_line(&lua, Some(line(9)));
    let cross = lua
        .create_function(|lua, ()| {
            Ok(authored(lua, make_lua_runtime_error("boom"))
                .at
                .map(|at| at.start_line.get()))
        })
        .expect("the callback builds");
    lua.globals()
        .set("cross", cross)
        .expect("the callback installs");
    let at: Option<u32> = lua
        .load("local x = 1\nreturn (cross())")
        .set_name("line 20")
        .eval()
        .expect("the block runs");
    assert_eq!(
        at,
        Some(21),
        "the running author frame wins over the call line"
    );
}

#[test]
fn a_lua_message_is_a_lua_runtime_failure_with_the_default_prose() {
    let error = make_lua_runtime_error("a refused edit");
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert_eq!(error.message, "a refused edit");
    assert_eq!(error.prose, ErrorCode::LuaRuntime.prose());
    assert_eq!(error_kind(&error), ErrorKind::Lua);
}

#[test]
fn a_compile_failure_names_its_region_as_its_section() {
    let region = "section `S` prologue";
    let error = make_lua_compile_error(region, 7, "syntax error near '='");
    assert_eq!(error.code, ErrorCode::LuaCompile);
    assert_eq!(
        error.message,
        "lua compilation error at section `S` prologue (line 7): syntax error near '='"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Section),
        Some(&Value::from(region))
    );
    assert_eq!(
        (error_kind(&error), error_fields(&error)),
        (ErrorKind::Lua, Vec::new())
    );
}

#[test]
fn the_typed_failures_keep_their_text_and_name_their_facts() {
    for (resource, text, tag) in [
        (
            QuotaResource::LogEvent,
            "lua log event quota exceeded",
            "log_event",
        ),
        (
            QuotaResource::LogByte,
            "lua log byte quota exceeded",
            "log_byte",
        ),
    ] {
        let quota = make_lua_quota_error(resource);
        assert_eq!(quota.message, text);
        assert_eq!(quota.facts.get(&ErrorFact::Reason), Some(&Value::from(tag)));
        assert_eq!(error_kind(&quota), ErrorKind::Lua);
    }
    let exhausted = make_context_exhausted_error("manual");
    assert_eq!(exhausted.message, "context exhausted: manual");
    assert_eq!(error_fields(&exhausted), vec![string("reason", "manual")]);
    assert_eq!(
        make_tool_loop_exhausted_error().message,
        "tool-call loop did not converge"
    );
}

#[test]
fn a_task_failure_names_its_task() {
    for (error, kind) in [
        (
            make_task_not_owned_error(&task("0.1")),
            ErrorKind::TaskNotOwned,
        ),
        (
            make_task_consumed_error(&task("0.1")),
            ErrorKind::TaskConsumed,
        ),
        (make_task_canceled_error(&task("0.1")), ErrorKind::Canceled),
    ] {
        assert_eq!(error.facts.get(&ErrorFact::Task), Some(&Value::from("0.1")));
        assert_eq!(
            (error_kind(&error), error_fields(&error)),
            (kind, vec![string("task", "0.1")]),
            "{error:?}"
        );
    }
    assert_eq!(
        make_task_canceled_error(&task("0.1")).message,
        "task `0.1` was canceled"
    );
}

#[test]
fn an_internal_fault_keeps_its_message_whole_and_its_site() {
    let message = format!("tool call counts: id {:?} could not be read", "web/fetch");
    let site = std::panic::Location::caller();
    let error = make_internal_at_error(Cow::Owned(message.clone()), site);
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(
        error.message,
        format!("internal invariant violated: {message}")
    );
    assert_eq!(error.prose, ErrorCode::Internal.prose());
    assert_eq!(
        error.at,
        Some(SourceSpan::line(
            site.file(),
            NonZeroU32::new(site.line()).expect("a line is non-zero")
        ))
    );
    assert_eq!(error_kind(&error), ErrorKind::Internal);
}
