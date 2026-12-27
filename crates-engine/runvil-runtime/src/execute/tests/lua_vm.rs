//! Tests for the scheduler-mode section VM built through the executor's
//! real `setup_section_vm` setup path.

mod coroutine;
mod errors;
mod globals;
mod models_loop_contract;
mod quota;
mod shims;

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use mlua::{MultiValue, Thread};
use runvil_engine_types::untrusted::GuardNonce;
use runvil_lua::test_support::answer_envelope;
use runvil_lua::{
    Answer, Library, LibraryKey, LuaProgram, Request, SectionRead, SectionVm, ToolSet, YieldParse,
};
use runvil_types::{ModelBindings, ToolDescriptor, ToolId};
use serde_json::json;

use crate::execute::section_context::setup_section_vm;
use crate::test_support::recording::null_emitter;
use crate::test_support::scenario::{TEST_SEED, test_binding};

#[track_caller]
fn test_models() -> ModelBindings {
    let mut set = ModelBindings::default();
    set.push(test_binding("fast", "a fast model", "test-model"));
    set
}

#[track_caller]
fn stub_tool() -> ToolDescriptor {
    ToolId::parse("tools/echo")
        .expect("valid id")
        .into_tool_info("echo tool", json!({ "type": "object" }))
}

#[track_caller]
fn test_tools() -> ToolSet {
    ToolSet::new(
        Vec::new(),
        std::collections::BTreeMap::new(),
        runvil_engine_types::tools::ToolCatalog::new([stub_tool()]).expect("one tool"),
    )
}

#[track_caller]
fn scheduler_vm(models: &ModelBindings, var: Option<&serde_json::Value>) -> SectionVm {
    scheduler_vm_with_tools(models, &ToolSet::default(), var)
}

#[track_caller]
fn scheduler_vm_with_tools(
    models: &ModelBindings,
    tools: &ToolSet,
    var: Option<&serde_json::Value>,
) -> SectionVm {
    set_up_vm(&VmBinds {
        section: "Test",
        tools,
        models,
        var,
        item: None,
    })
}

const TEST_FILE: &str = "agents/test.md";

struct VmBinds<'a> {
    section: &'a str,
    tools: &'a ToolSet,
    models: &'a ModelBindings,
    var: Option<&'a serde_json::Value>,
    item: Option<&'a serde_json::Value>,
}

#[track_caller]
fn set_up_vm(binds: &VmBinds<'_>) -> SectionVm {
    set_up_named_vm(binds, &Arc::from(binds.section))
}

#[test]
fn log_and_library_callbacks_share_the_frame_label_until_teardown() {
    let name: Arc<str> = Arc::from("Draft");
    let vm = set_up_named_vm(
        &VmBinds {
            section: &name,
            tools: &ToolSet::default(),
            models: &ModelBindings::default(),
            var: None,
            item: None,
        },
        &name,
    );
    // The frame, log, begin_load and end_load each own a handle.
    assert_eq!(Arc::strong_count(&name), 4);
    vm.teardown(&null_emitter(), &name);
    assert_eq!(Arc::strong_count(&name), 1);
}

#[track_caller]
fn set_up_named_vm(binds: &VmBinds<'_>, name: &Arc<str>) -> SectionVm {
    let emitter = null_emitter();
    let vm = SectionVm::new_for_section(
        &GuardNonce::from_seed(&TEST_SEED),
        &Arc::new(binds.tools.clone()),
        &Arc::new(binds.models.clone()),
        &emitter,
        binds.section,
    )
    .expect("the section VM builds");
    let args = json!({});
    let sys = json!({});
    let set = binds.models;
    let selection = Arc::new(Mutex::new(set.binding("default").cloned()));
    let read = |path: String, _| -> std::result::Result<SectionRead, runvil_types::Error> {
        Ok(SectionRead::Missing(crate::error::make_lua_runtime_error(
            format!("section `{path}` not found"),
        )))
    };
    let resolve = |path: String| -> std::result::Result<(LibraryKey, String), runvil_types::Error> {
        Err(crate::error::make_lua_runtime_error(format!(
            "section `{path}` not found"
        )))
    };
    let load = |key: &LibraryKey| -> std::result::Result<Library, runvil_types::Error> {
        Err(crate::error::make_lua_runtime_error(format!(
            "library `{}` not found",
            key.identity()
        )))
    };
    setup_section_vm(
        vm,
        &args,
        sys,
        binds.var,
        binds.item,
        &selection,
        &emitter,
        name,
        TEST_FILE,
        24,
        &[],
        false,
        read,
        resolve,
        load,
        |template, _, _| Ok(template.to_owned()),
    )
    .expect("the setup installs")
}

#[track_caller]
fn start(vm: &SectionVm, source: &str) -> (Thread, MultiValue) {
    let function = vm
        .lua()
        .load(source)
        .into_function()
        .expect("the driver chunk compiles");
    let thread = vm
        .lua()
        .create_thread(function)
        .expect("the driver thread creates");
    let yielded = thread
        .resume::<MultiValue>(())
        .expect("the driver yields its request");
    (thread, yielded)
}

#[track_caller]
fn yielded_request(vm: &SectionVm, source: &str) -> Request {
    let (_thread, yielded) = start(vm, source);
    parse_request(vm, yielded)
}

#[track_caller]
fn parse_request(vm: &SectionVm, yielded: MultiValue) -> Request {
    let value = yielded.into_iter().next().expect("one yielded value");
    match Request::from_yield(vm.lua(), &value) {
        YieldParse::Request(request) => request,
        other => panic!("the shim yield is a well-formed request, got {other:?}"),
    }
}

#[track_caller]
fn resume_with(vm: &SectionVm, thread: &Thread, answer: Answer) -> MultiValue {
    let (envelope, _retained) =
        answer_envelope(vm.lua(), Ok(answer)).expect("the envelope renders");
    thread
        .resume::<MultiValue>(envelope)
        .expect("the coroutine accepts the answer")
}

#[track_caller]
fn compile_block(source: &str) -> LuaProgram {
    LuaProgram::compile(source, "prompt", "section `Test` prologue", NonZeroU32::MIN)
        .expect("the driver block compiles")
}
