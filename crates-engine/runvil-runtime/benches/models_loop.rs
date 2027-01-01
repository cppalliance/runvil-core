//! Benchmarks for the active executor paths: `models.loop` (its rules
//! run in Rust behind the trampoline in `__impl_coro.lua`, which yields
//! one `chat` request per round to the scheduler) over one scripted
//! terminal turn, which is the round-overhead gate the plan's checkpoints
//! compare against, and an uncompactable precheck overflow, which runs
//! zero rounds and measures the overflow failure path.
//!
//! Run with `cargo bench -p runvil-runtime`.

// The criterion_group! macro expansion generates an undocumented public
// entry point; bench targets have no docs contract.
#![expect(
    missing_docs,
    reason = "the criterion_group! macro expansion generates an undocumented public entry point; bench targets have no docs contract"
)]

use std::num::NonZeroU32;
use std::sync::Arc;

use criterion::{Criterion, criterion_group, criterion_main};
use runvil_engine_types::seed::RunSeed;
use runvil_prompt::Prompt;
use runvil_runtime::test_support::scripted_chat::{ScriptedChat, ScriptedReply};
use runvil_runtime::test_support::{drive, perform_locally};
use runvil_runtime::{Effect, EffectAnswer, Run, RunParams};
use runvil_types::{
    Error, ErrorCode, ModelCatalog, ModelDescriptor, ModelId, ThinkingSupport, Timestamp,
};

/// The fixed seed every bench run starts from.
const SEED: RunSeed = RunSeed::from_bytes([1; 32]);

/// A scripted model whose every round gets the same terminal-text reply,
/// so a `models.loop` bench measures exactly one round per iteration.
fn bench_chat() -> ScriptedChat {
    ScriptedChat::repeating(ScriptedReply::Text {
        model: "bench-model".to_owned(),
        content: "bench reply".to_owned(),
        finish_reason: Some("stop".to_owned()),
        reasoning: None,
        metrics: None,
    })
}

/// The model catalog the bench prompts resolve against; `context` sizes the
/// one model's window.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn bench_catalog(context: u32) -> ModelCatalog {
    ModelCatalog::new([ModelDescriptor::new(
        ModelId::new("test", "bench-model").expect("the bench model id is valid"),
        "A general model for benches",
        NonZeroU32::new(context).expect("the bench context is non-zero"),
        ThinkingSupport::Switchable,
    )])
    .expect("the bench catalog has a single unique model")
}

/// One section driving `models.loop` over its context.
const LOOP_PROMPT: &str = "---\nname: bench_loop\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n\
    ```lua\n\
    context:user('hi')\n\
    return models.loop()\n\
    ```\n";

/// Parses the loop prompt once for the whole benchmark.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn parse_loop_prompt() -> Prompt {
    Prompt::parse(&|_: &str| Ok(LOOP_PROMPT.to_owned()), "prompt").expect("the bench prompt parses")
}

/// Runs `prompt` on a `context`-token window, on the serial driver: every
/// effect is performed in process, and every round is answered by `chat`.
/// A prompt the run's start checks refuse ends with the refusal.
fn run_once(prompt: &Prompt, chat: &ScriptedChat, context: u32) -> Result<String, Error> {
    let catalog = bench_catalog(context);
    let selection = runvil_types::ModelSelection {
        selected_model: catalog.models().first().map(|m| m.id().clone()),
        ..Default::default()
    };
    let ctx = RunParams::new(SEED, Timestamp::UNIX_EPOCH).with_models(catalog, selection);
    let run = Run::new(Arc::new(prompt.clone()), "{}", ctx);
    let (result, _) = drive(run, |_, effect| {
        perform_locally(effect, &mut |round| {
            let Effect::Chat {
                binding,
                messages,
                tools,
                ..
            } = round
            else {
                unreachable!("perform_locally hands the model only chat effects");
            };
            let answer = chat.infer_now(messages, tools, binding);
            let model = Box::new(binding.render_info());
            EffectAnswer::Chat(answer.map(|response| (Box::new(response), model)))
        })
    });
    result
}

/// One `models.loop` turn end to end: parse is excluded, so the measurement
/// covers VM setup, projection, the round, and the terminal-record append.
fn models_loop(c: &mut Criterion) {
    let chat = bench_chat();
    let prompt = parse_loop_prompt();
    c.bench_function("models_loop", |b| {
        b.iter(|| {
            let result = run_once(&prompt, &chat, 131_072);
            assert!(result.is_ok(), "the loop bench run succeeds: {result:?}");
        });
    });
    assert!(
        chat.call_count() > 0,
        "every loop iteration is exactly one request"
    );
}

/// The precheck exhaustion path: a one-token context window overflows the
/// request precheck before any dispatch, and with only one user turn raises
/// typed context exhaustion without a single request.
#[expect(
    clippy::expect_used,
    reason = "bench setup panics on construction failure, which is the desired behavior"
)]
fn precheck_exhaustion(c: &mut Criterion) {
    let chat = bench_chat();
    let prompt = parse_loop_prompt();
    c.bench_function("precheck_exhaustion", |b| {
        b.iter(|| {
            let error = run_once(&prompt, &chat, 1)
                .expect_err("a one-token window must exhaust at the precheck");
            assert_eq!(
                error.code,
                ErrorCode::ContextExhausted,
                "an uncompactable overflow raises context_exhausted: {}",
                error.located_message()
            );
        });
    });
    assert_eq!(
        chat.call_count(),
        0,
        "the precheck overflow never reaches the wire"
    );
}

criterion_group!(benches, models_loop, precheck_exhaustion);
criterion_main!(benches);
