//! The greeter: one caller loop that parses a prompt, builds its run with
//! a canned model and a shout tool, steps the run, answers every effect it
//! hands back, logs every event, and prints the result.
//!
//! The facade suite includes this file as a module and runs `greet`, so
//! the items it reaches are `pub`.

use std::error::Error;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_context::InferenceResponse;
use runvil_engine::ToolCatalog;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{EffectAnswer, LiveWork, VfsAsker, VfsReceipt};
use runvil_engine::event::Event;
use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
use runvil_types::{ModelDescriptor, ModelId, ThinkingSupport, Timestamp, ToolId, ToolOutput};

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

/// Returns a local answer unchanged. Otherwise answers a file operation
/// through its access view, the model with `hi there`, a render with the
/// offered tools unchanged, the shout tool with the trusted `HI THERE`,
/// and a timer as fired at once. A caller with a real clock waits for the
/// requested duration before answering a timer.
#[must_use]
pub fn answer(work: LiveWork) -> EffectAnswer {
    match work {
        LiveWork::Answer(answer) => answer,
        // The access reaches the files the operation works on, so the
        // loop performs the operation without reading which they are. Who
        // asked settles the answer. A tool call that asked gets the whole
        // outcome from its caller, and the run takes the receipt. The
        // shout tool asks for no file, so no effect here takes that arm.
        LiveWork::Vfs { asker, access, op } => {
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
        LiveWork::Chat {
            binding, request, ..
        } => EffectAnswer::Chat(
            InferenceResponse::text(request.model().name(), "hi there")
                .map(|reply| (Box::new(reply), Box::new(binding.render_info()))),
        ),
        LiveWork::Render { offered, .. } => EffectAnswer::Render(offered),
        LiveWork::ToolCall { .. } => EffectAnswer::ToolCall(Ok(ToolOutput::trusted("HI THERE"))),
        LiveWork::Timer { .. } => EffectAnswer::Timer,
    }
}

/// Runs the greeter from `source` and returns its text.
///
/// # Errors
///
/// Returns an error if parsing or live preparation fails or the run ends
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
    let selection = runvil_types::ModelSelection {
        selected_model: Some(model.id().clone()),
        ..Default::default()
    };
    let ctx = ctx
        .with_tools(catalog)
        .with_models(runvil_types::ModelCatalog::new([model])?, selection);

    // 4. Give the params a cancel flag, keep a clone for anything that may
    //    need to stop the run, and create the run.
    let cancel = CancelHandle::new();
    let mut run = Run::new(Arc::new(prompt), "{}", ctx.with_cancel(cancel.clone()));

    // 5. Step until Done, logging events and answering each effect once.
    //    Prepare live work even though the model catalog stays the same.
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
                for issued in effects {
                    if withdrawn.contains(&issued.id()) {
                        run.resume(issued.id(), EffectAnswer::Dropped);
                    } else {
                        let (id, _, work) = run.prepare_live(issued)?.into_parts();
                        run.resume(id, answer(work));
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
