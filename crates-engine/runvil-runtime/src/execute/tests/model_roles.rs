//! Tests for reading a section's current model through the VM and the shared model set.

use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_lua::{SectionVm, ToolSet};
use runvil_types::{
    ModelBinding, ModelBindingOptions, ModelBindings, ModelDescriptor, ModelId, ModelRole,
    ModelTarget, ThinkingSupport,
};
use serde_json::json;

use crate::Result;
use crate::test_support::recording::null_emitter;
use crate::test_support::scenario::TEST_SEED;

#[track_caller]
fn chunk(source: &str) -> runvil_lua::LuaProgram {
    runvil_lua::LuaProgram::compile(
        source,
        "prompt",
        "chunk",
        NonZeroU32::new(1).expect("compile source line is non-zero"),
    )
    .expect("test Lua must compile")
}

fn ctx(window: u32) -> NonZeroU32 {
    NonZeroU32::new(window).expect("test context window is non-zero")
}

fn test_id(name: &str) -> ModelId {
    ModelId::new("test", name).expect("test model alias is valid")
}

fn bound_role(
    label: &str,
    description: &str,
    model: &str,
    window: u32,
    thinking: Option<bool>,
) -> ModelBinding {
    ModelBinding::new(
        ModelTarget::role(ModelRole::new(label).expect("valid test role")),
        description,
        test_id(model),
        ModelBindingOptions::new().with_thinking(thinking),
        ctx(window),
    )
    .with_catalog_info(ModelDescriptor::new(
        test_id(model),
        description,
        ctx(window),
        ThinkingSupport::Switchable,
    ))
}

fn shared_models(bindings: Vec<ModelBinding>) -> Arc<ModelBindings> {
    let mut set = ModelBindings::default();
    for binding in bindings {
        set.push(binding);
    }
    Arc::new(set)
}

fn shared_tools() -> Arc<ToolSet> {
    Arc::new(ToolSet::default())
}

fn section_vm_with_models(
    models: &Arc<ModelBindings>,
    emitter: &Emitter,
    section: &str,
) -> Result<SectionVm> {
    let mut vm = SectionVm::new_for_section(
        &GuardNonce::from_seed(&TEST_SEED),
        &shared_tools(),
        models,
        emitter,
        section,
    )?
    .inject_test_values(&json!({}), &json!({}))
    .map_err(|failure| failure.teardown(emitter, section))?;
    vm.install_engine_globals(emitter, section)?;
    vm.install_coro_shims(24)?;
    Ok(vm)
}

fn run_model_chunk(vm: &SectionVm, models: &ModelBindings, source: &str) -> Result<()> {
    let program = chunk(source);
    let mut step = vm.start_block_coro(&program)?;
    loop {
        let (thread, values) = match step {
            runvil_lua::CoroStep::Done(_) => return Ok(()),
            runvil_lua::CoroStep::Yielded(thread, values) => (thread, values),
        };
        let answer = match vm.request_from_yield(&values) {
            runvil_lua::YieldParse::Request(runvil_lua::Request::ModelSelect {
                target,
                changes,
                reset_thinking,
                set_current,
            }) => (|| {
                let base = match target {
                    runvil_lua::ModelSelectTarget::Name(name) => {
                        models.binding(&name).cloned().ok_or_else(|| {
                            crate::error::make_lua_runtime_error(format!(
                                "the caller supplied no model for the {name} role"
                            ))
                        })?
                    }
                    runvil_lua::ModelSelectTarget::Handle(binding) => *binding,
                };
                let selected = base.configure(changes, reset_thinking)?;
                if set_current {
                    vm.set_current_model(selected.clone())?;
                }
                Ok(runvil_lua::Answer::ModelHandle(Box::new(selected)))
            })(),
            runvil_lua::YieldParse::Request(other) => {
                panic!("unexpected model_roles request: {other:?}")
            }
            runvil_lua::YieldParse::Refused(refusal) => Err(refusal),
            runvil_lua::YieldParse::Malformed(failure) => return Err(failure),
        };
        step = vm.resume_block_coro_answer(&program, &thread, answer)?;
    }
}

fn resolve_section_model(vm: &SectionVm) -> Result<Option<ModelBinding>> {
    vm.current_model()
}

#[path = "model_roles-always.rs"]
mod always;
#[path = "model_roles-integration.rs"]
mod integration;
#[path = "model_roles-lists.rs"]
mod lists;
