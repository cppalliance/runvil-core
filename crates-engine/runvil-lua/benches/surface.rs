//! Benchmarks for the active unified-surface leaf paths in the Lua boundary:
//! building the section's `messages` list and per-dispatch projection.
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
use runvil_engine_types::emitter::{Emitter, EventSink};
use runvil_engine_types::seed::RunSeed;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_lua::{
    LuaProgram, MessageContent, MessageRecord, SectionVm, ToolCallRecord, ToolSet, project_messages,
};
use runvil_types::{MessageRole, ModelBindings};
use serde_json::json;

const SECTION: &str = "Bench";

/// An emitter over a sink nobody drains: the bench measures the VM, not
/// the reports.
fn emitter() -> Emitter {
    Emitter::root(EventSink::default(), false)
}

/// A section VM with Engine values injected, so the section's `messages`
/// list is installed as the executor installs it.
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
    .expect("value injection installs the messages list")
}

/// Builds one conversation in the section's Rust-backed `messages` list:
/// the chainable builder calls, each validating the record it adds. Each
/// iteration runs on a fresh VM, built and dropped outside the measured
/// time, so every run starts from an empty list.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn message_building(c: &mut Criterion) {
    let program = LuaProgram::compile(
        "messages:system('you are careful')\n\
         messages:user('summarize this')\n\
         messages:assistant('a summary')\n\
         messages:user('now shorter')\n\
         return #messages",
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
    let text = |role: MessageRole, body: &str| MessageRecord {
        role,
        content: MessageContent::Text(body.to_owned()),
        tool_calls: Vec::new(),
        tool_call_id: None,
        meta: None,
        output: Vec::new(),
        is_error: false,
    };
    let messages = vec![
        text(MessageRole::System, "you are careful"),
        text(MessageRole::User, "summarize this"),
        text(MessageRole::Assistant, "a summary"),
        text(MessageRole::User, "now with tools"),
        MessageRecord {
            tool_calls: vec![ToolCallRecord::new(
                "call_1",
                "echo",
                json!({ "value": "polish" }),
            )],
            ..text(MessageRole::Assistant, "")
        },
        MessageRecord {
            tool_call_id: Some("call_1".to_owned()),
            ..text(MessageRole::Tool, "echoed: polish")
        },
        text(MessageRole::Assistant, "refined text"),
    ];
    c.bench_function("projection", |b| {
        b.iter(|| {
            project_messages(std::hint::black_box(&messages)).expect("the conversation projects");
        });
    });
}

criterion_group!(benches, message_building, projection);
criterion_main!(benches);
