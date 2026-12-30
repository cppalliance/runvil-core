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
fn answer_model_request(
    vm: &SectionVm,
    models: &ModelBindings,
    request: Request,
) -> Option<std::result::Result<Answer, runvil_types::Error>> {
    match request {
        Request::ModelSelect {
            target,
            changes,
            reset_thinking,
            set_current,
        } => Some((|| {
            let base = match target {
                runvil_lua::ModelSelectTarget::Role(role) => {
                    models.binding(role.as_str()).cloned().ok_or_else(|| {
                        crate::error::make_lua_runtime_error(format!(
                            "the caller supplied no model for the {} role",
                            role.as_str()
                        ))
                    })?
                }
                runvil_lua::ModelSelectTarget::Handle(binding) => *binding,
            };
            let selected = base.configure(changes, reset_thinking)?;
            if set_current {
                vm.set_current_model(selected.clone())?;
            }
            Ok(Answer::ModelHandle(Box::new(selected)))
        })()),
        Request::ModelCurrent => Some(match vm.current_model() {
            Ok(Some(binding)) => Ok(Answer::ModelHandle(Box::new(binding))),
            Ok(None) => Err(crate::error::make_lua_runtime_error(
                "the caller supplied no model",
            )),
            Err(error) => Err(error),
        }),
        Request::ModelAvailable { .. } => Some(Ok(Answer::ModelList(Vec::new()))),
        _ => None,
    }
}

/// Drives `program` through `vm`, auto-answering any `models.*` requests from
/// `models` (including yield-parse refusals) until the block completes or
/// yields a non-model request.
#[track_caller]
fn run_models_block(
    vm: &SectionVm,
    models: &ModelBindings,
    program: &LuaProgram,
) -> crate::Result<runvil_lua::CoroStep> {
    let mut step = vm.start_block_coro(program)?;
    loop {
        let (thread, values) = match step {
            runvil_lua::CoroStep::Done(done) => return Ok(runvil_lua::CoroStep::Done(done)),
            runvil_lua::CoroStep::Yielded(thread, values) => (thread, values),
        };
        let answer = match vm.request_from_yield(&values) {
            YieldParse::Request(req) => match answer_model_request(vm, models, req) {
                Some(answer) => answer,
                None => return Ok(runvil_lua::CoroStep::Yielded(thread, values)),
            },
            YieldParse::Refused(refusal) => Err(refusal),
            YieldParse::Malformed(failure) => return Err(failure),
        };
        step = vm.resume_block_coro_answer(program, &thread, answer)?;
    }
}

#[track_caller]
fn start(vm: &SectionVm, source: &str) -> (Thread, MultiValue) {
    let models = test_models();
    let function = vm
        .lua()
        .load(source)
        .into_function()
        .expect("the driver chunk compiles");
    let thread = vm
        .lua()
        .create_thread(function)
        .expect("the driver thread creates");
    let mut yielded = thread
        .resume::<MultiValue>(())
        .expect("the driver yields its request");
    loop {
        let value = yielded.iter().next().cloned().unwrap_or(mlua::Value::Nil);
        let answer = match Request::from_yield(vm.lua(), &value) {
            YieldParse::Request(req) => match answer_model_request(vm, &models, req) {
                Some(answer) => answer,
                None => return (thread, yielded),
            },
            YieldParse::Refused(_) | YieldParse::Malformed(_) => return (thread, yielded),
        };
        let (envelope, _) = answer_envelope(vm.lua(), answer).expect("the envelope renders");
        yielded = thread
            .resume::<MultiValue>(envelope)
            .expect("the coroutine accepts the answer");
    }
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
