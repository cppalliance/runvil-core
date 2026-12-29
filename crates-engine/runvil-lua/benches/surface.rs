//! Benchmarks for the active unified-surface leaf paths in the Lua boundary:
//! building the section's context and per-dispatch projection.
//!
//! Run with `cargo bench -p runvil-lua --features test-support`.

// The criterion_group! macro expansion generates an undocumented public
// entry point; bench targets have no docs contract.
#![expect(
    missing_docs,
    reason = "the criterion_group! macro expansion generates an undocumented public entry point; bench targets have no docs contract"
)]

use std::num::NonZeroU32;
use std::sync::Arc;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use runvil_context::{Conversation, InferenceResponse, Record, SharedItem};
use runvil_engine_types::emitter::{Emitter, EventSink};
use runvil_engine_types::seed::RunSeed;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_lua::{LuaProgram, SectionVm, ToolSet};
use runvil_types::{ModelBindings, ToolCall, ToolReply};
use serde_json::json;

const SECTION: &str = "Bench";

/// An emitter over a sink nobody drains: the bench measures the VM, not
/// the reports.
fn emitter() -> Emitter {
    Emitter::root(EventSink::default(), false)
}

/// A section VM with the same context injection as the executor.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn builder_vm() -> SectionVm {
    SectionVm::new_for_section(
        &GuardNonce::from_seed(&RunSeed::from_bytes([1; 32])),
        &Arc::new(ToolSet::default()),
        &Arc::new(ModelBindings::default()),
        &emitter(),
        SECTION,
    )
    .expect("the bench VM builds")
    .inject_test_values(&json!({}), &json!({}))
    .expect("value injection installs the context")
}

/// Builds one conversation through the section context. Each append
/// validates its content before adding a record. Each
/// iteration runs on a fresh VM, built and dropped outside the measured
/// time, so every run starts from an empty list.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn message_building(c: &mut Criterion) {
    let program = LuaProgram::compile(
        "context:system('you are careful')\n\
         context:user('summarize this')\n\
         context:assistant('a summary')\n\
         context:user('now shorter')",
        "prompt",
        "bench",
        NonZeroU32::MIN,
    )
    .expect("the builder chunk compiles");
    let emitter = emitter();
    c.bench_function("message_building", |b| {
        b.iter_batched(
            builder_vm,
            |vm| {
                vm.run_chunk(&program, &emitter, SECTION)
                    .expect("the builder chunk runs");
                vm
            },
            BatchSize::SmallInput,
        );
    });
}

/// Projects one conversation covering the active shapes: leading system,
/// alternating user and assistant text, and one complete tool exchange.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn projection(c: &mut Criterion) {
    let mut messages = Conversation::default();
    for item in [
        SharedItem::system("you are careful"),
        SharedItem::user("summarize this"),
        SharedItem::assistant("a summary"),
        SharedItem::user("now with tools"),
    ] {
        messages
            .push(Record::exact(item).expect("valid item"))
            .expect("valid order");
    }
    let call =
        ToolCall::from_parts("call_1", "echo", json!({ "value": "polish" })).expect("valid call");
    let result = ToolReply::text(&call, "echoed: polish");
    let response = InferenceResponse::tool_calls("local", vec![call]).expect("valid response");
    messages
        .append_exchange(&response, vec![result])
        .expect("valid exchange");
    let last = Record::exact(SharedItem::assistant("refined text")).expect("valid answer");
    c.bench_function("projection", |b| {
        b.iter_batched(
            || {
                let mut branch = messages.clone();
                branch.push(last.clone()).expect("valid continuation");
                branch
            },
            |branch| branch.project().expect("the conversation projects"),
            criterion::BatchSize::SmallInput,
        );
    });
}

criterion_group!(benches, message_building, projection);
criterion_main!(benches);
