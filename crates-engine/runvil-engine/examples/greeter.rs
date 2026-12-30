//! The greeter: one caller loop that parses a prompt, builds its run with
//! a canned model and a shout tool, steps the run, answers every effect it
//! hands back, logs every event, and prints the result.
//!
//! The facade suite includes this file as a module and runs `greet`, so
//! the items it reaches are `pub`.

use std::collections::BTreeMap;
use std::error::Error;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_context::InferenceResponse;
use runvil_engine::ToolCatalog;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{
    Effect, EffectAnswer, IssuedEffect, ModelQuery, ModelQueryAnswer, ModelTarget, VfsAsker,
    VfsReceipt,
};
use runvil_engine::event::Event;
use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
use runvil_types::{
    ModelDescriptor, ModelId, ModelRole, ThinkingSupport, Timestamp, ToolId, ToolOutput,
};

/// Writes a note, asks the default model to reply, and shouts the reply.
pub const GREETER: &str = concat!(
    "---\n",
    "name: greeter\n",
    "description: Writes a note, asks a model to reply, and shouts the reply.\n",
    "runvil: 0\n",
    "---\n\n",
    "## Greet\n\n",
    "```lua\n",
    "store.write('note.md', 'hello')\n",
    "local reply = models.infer(store.read('note.md'))\n",
    "return tools.call('example/text/shout', { text = reply })\n",
    "```\n",
);

/// Answers a file effect through the access it holds, the model with
/// `hi there`, a render with the offered tools unchanged, the shout tool
/// with the trusted `HI THERE`, and a timer as fired at once. A caller
/// with a real clock waits `seconds` before answering a timer.
#[must_use]
pub fn answer(effect: Effect) -> EffectAnswer {
    match effect {
        // The access reaches the files the operation works on, so the
        // loop performs the operation without reading which they are. Who
        // asked settles the answer. A tool call that asked gets the whole
        // outcome from its caller, and the run takes the receipt. The
        // shout tool asks for no file, so no effect here takes that arm.
        Effect::Vfs { asker, access, op } => {
            let outcome = access.perform(&op);
            match asker {
                VfsAsker::Tool { .. } => {
                    EffectAnswer::VfsReceipt(outcome.map(|outcome| VfsReceipt::of(&outcome)))
                }
                // A `store` call of the prompt's Lua resumes with the
                // whole outcome.
                VfsAsker::Lua { .. } => EffectAnswer::Vfs(outcome),
            }
        }
        Effect::Chat { binding, .. } => EffectAnswer::Chat(
            InferenceResponse::text("canned", "hi there")
                .map(|reply| (Box::new(reply), Box::new(binding.render_info()))),
        ),
        Effect::Render { offered, .. } => EffectAnswer::Render(offered),
        Effect::ToolCall { .. } => EffectAnswer::ToolCall(Ok(ToolOutput::trusted("HI THERE"))),
        Effect::Timer { .. } => EffectAnswer::Timer,
        Effect::Models(query) => {
            let canned = ModelId::new("example", "canned").ok().map(|id| {
                ModelDescriptor::new(
                    id,
                    "Canned greeter model",
                    NonZeroU32::new(4096),
                    ThinkingSupport::Never,
                )
            });
            EffectAnswer::Models(match query {
                ModelQuery::List { kind } => {
                    let entries = canned
                        .into_iter()
                        .filter(|info| kind.is_none_or(|k| info.kind == Some(k)))
                        .collect();
                    ModelQueryAnswer::List(entries)
                }
                ModelQuery::Resolve {
                    target: ModelTarget::Role(_) | ModelTarget::Id(_),
                    ..
                } => ModelQueryAnswer::Resolved(canned.map(Box::new)),
            })
        }
    }
}

/// Runs the greeter from `source` and returns its text.
///
/// # Errors
///
/// Returns an error when the greeter fails to parse or the run ends
/// without text, as it does when its first step finds that the params
/// cannot satisfy the prompt.
///
/// # Panics
///
/// Panics if a successful run lacks its start event or was canceled.
pub fn greet(source: &str) -> Result<String, Box<dyn Error>> {
    // 1. Parse the greeter. A prompt that fails to parse never runs.
    let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "greeter.md")?;

    // 2. Build the params. A live caller draws the seed's 32 bytes from a
    //    CSPRNG; the example fixes them.
    let ctx = RunParams::new(RunSeed::from_bytes([7; 32]), Timestamp::UNIX_EPOCH);

    // 3. Offer the shout tool and give the canned model the `default`
    //    role. The run's first step checks them against the prompt.
    let shout = ToolId::parse("example/text/shout")?.into_tool_info(
        "Returns the text in capital letters.",
        serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}}),
    );
    let catalog = ToolCatalog::new([shout])?;
    let model = ModelDescriptor::new(
        ModelId::new("test", "canned")?,
        "Always replies hi there",
        NonZeroU32::new(8_192).ok_or("a context window is never zero")?,
        ThinkingSupport::Never,
    );
    let ctx = ctx
        .with_tools(catalog)
        .with_models(BTreeMap::from([(ModelRole::Default, model)]));

    // 4. Give the params a cancel flag, keep a clone for anything that may
    //    need to stop the run, and create the run.
    let cancel = CancelHandle::new();
    let mut run = Run::new(Arc::new(prompt), "{}", ctx.with_cancel(cancel.clone()));

    // 5. Step until Done, logging each step's events and answering each
    //    effect exactly once: an effect the step withdraws is dropped
    //    instead of performed.
    let mut log: Vec<Event> = Vec::new();
    let result = loop {
        match run.step() {
            Step::Pending {
                effects,
                events,
                withdrawn,
                ..
            } => {
                log.extend(events);
                for IssuedEffect { id, effect, .. } in effects {
                    if withdrawn.contains(&id) {
                        run.resume(id, EffectAnswer::Dropped);
                    } else {
                        run.resume(id, answer(effect));
                    }
                }
            }
            Step::Done { result, events, .. } => {
                log.extend(events);
                break result;
            }
        }
    };

    // 6. A failed start can precede the first event. Check the log only
    //    after the run succeeds.
    let text = result
        .map_err(|error| format!("the greeter did not finish: {}", error.located_message()))?;
    assert!(matches!(log.first(), Some(Event::RunStarted { .. })));
    assert!(!cancel.is_canceled());
    Ok(text)
}

fn main() -> Result<(), Box<dyn Error>> {
    let text = greet(GREETER)?;
    assert_eq!(text, "HI THERE");
    println!("{text}");
    Ok(())
}
