//! Scheduler-side tests, split by seam into the `walk`, `preamble`, `fanout`,
//! `concurrency`, `chain_model`, `fanout_model`, and `failures` submodules.
//! The model sets `default_models` and `three_models`, their scenarios
//! `scheduler_scenario` and `chain_scenario`, the section builder `sections`,
//! the concurrency ceiling `ceiling`, the round and timer matchers `asks` and
//! `is_timer`, the prompt readers
//! `request_prompts` and `issued_prompts`, the replaying `recorded`, and
//! the task-lifecycle counter `terminal_count` with its event matchers live
//! here because more than one submodule uses them.

use std::num::NonZeroUsize;

use runvil_engine_types::event::Event;
use runvil_engine_types::ids::AbandonReason;

use super::*;
use crate::test_support::rig::RigTrace;
pub(super) use crate::test_support::scenario::sections_prompt as sections;
use crate::test_support::scenario::{infer_prompt, test_binding};

/// The model set a run with a one-model role map holds: one `default`
/// binding, which every section starts on. The scheduler's tests give no
/// role map, so they pre-fill the run's shared set directly.
fn default_models() -> ModelBindings {
    let mut set = ModelBindings::default();
    set.push(test_binding(
        "default",
        "A general model for tests",
        "test-model",
    ));
    set
}

/// A run of `source` over the [`default_models`], so the run starts with
/// that set.
pub(super) fn scheduler_scenario(source: impl Into<String>) -> Scenario {
    Scenario::new(source).models(default_models())
}

/// The model set the chain and fanout tests run over: the `default` binding
/// on `test-model`, `strong` on `model-b`, and `fast` on `model-c`.
pub(super) fn three_models() -> ModelBindings {
    let mut set = default_models();
    set.push(test_binding("strong", "A second model", "model-b"));
    set.push(test_binding("fast", "A third model", "model-c"));
    set
}

/// A run of `md` over the [`three_models`], so the run starts with that
/// set.
pub(super) fn chain_scenario(md: &str) -> Scenario {
    Scenario::new(md).models(three_models())
}

/// Like [`sections`], declaring `strong` and `fast` in frontmatter so
/// `chain_model` and `fanout_model` tests can resolve them.
pub(super) fn model_sections(sections: &[(&str, &str)]) -> String {
    let mut source =
        runvil_prompt::test_support::PromptSource::new().front("models: { strong: {}, fast: {} }");
    for &(heading, lua) in sections {
        if heading.is_empty() {
            source = source.preamble(lua);
        } else {
            source = source.section(heading, lua);
        }
    }
    source.build()
}

/// The run's concurrency ceiling narrowed to `n` admitted tasks.
#[track_caller]
pub(super) fn ceiling(n: usize) -> RunLimits {
    RunLimits {
        max_concurrency: NonZeroUsize::new(n).expect("the ceiling is non-zero"),
        ..RunLimits::default()
    }
}

/// Whether an effect is the model round a `models.infer(prompt)` sends,
/// for a scenario to hold and a test to release.
pub(super) fn asks(prompt: &str) -> impl Fn(&Effect) -> bool + 'static {
    let prompt = prompt.to_owned();
    move |effect| matches!(effect, Effect::Chat { .. }) && infer_prompt(effect) == prompt
}

/// Whether an effect is a timer, for a scenario to hold when the member
/// it races must win, and a test to release.
pub(super) fn is_timer(effect: &Effect) -> bool {
    matches!(effect, Effect::Timer { .. })
}

/// The prompt in each scripted request, in arrival order.
pub(super) fn request_prompts(scripted: &ScriptedChat) -> Vec<String> {
    scripted.user_prompts()
}

/// The prompt of each model round the run issued, in issue order, held
/// rounds included.
pub(super) fn issued_prompts(rig: &RigTrace) -> Vec<String> {
    rig.issued()
        .iter()
        .filter_map(|record| match record {
            EffectRecord::Chat { messages, .. } => {
                messages[0]["blocks"][0]["text"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .collect()
}

/// Whether `event` reports a task's start.
fn task_started(event: &Event) -> bool {
    matches!(event, Event::TaskStarted { .. })
}

/// Whether `event` reports a task's success.
fn task_succeeded(event: &Event) -> bool {
    matches!(event, Event::TaskSucceeded { .. })
}

/// Whether `event` reports a task's failure.
fn task_failed(event: &Event) -> bool {
    matches!(event, Event::TaskFailed { .. })
}

/// Whether `event` reports a task its owner canceled.
fn make_task_canceled_error(event: &Event) -> bool {
    matches!(event, Event::TaskCanceled { .. })
}

/// Whether `event` reports a task the run's end abandoned.
fn task_abandoned_by_run_end(event: &Event) -> bool {
    matches!(
        event,
        Event::TaskAbandoned {
            reason: AbandonReason::RunTerminated,
            ..
        }
    )
}

/// Counts the run's events `is` picks out.
fn terminal_count(trace: &Trace, is: fn(&Event) -> bool) -> usize {
    trace.events().iter().filter(|event| is(event)).count()
}

mod chain_model;
mod concurrency;
mod failures;
mod fanout;
mod fanout_model;
mod preamble;
mod walk;
