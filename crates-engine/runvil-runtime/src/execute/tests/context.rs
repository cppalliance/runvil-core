//! Shared params builders, prompt sources, parsers, stores, and task ids
//! for the execution suites.

use runvil_engine_types::ids::TaskId;
use runvil_prompt::test_support::PromptSource;

use super::*;
use crate::test_support::scenario::{TEST_SEED, TEST_STARTED_AT};

/// The scaffold the fanout-arm capability tests share: a `## Parent` that
/// fans `### Worker` out over one `alpha` member and returns the first arm's
/// text. The worker body and its sibling sections follow.
pub(super) fn arm_fanout() -> PromptSource {
    PromptSource::new().section(
        "Parent",
        "
        local r = tasks.fanout('Worker', {'alpha'})
        return r[1].text",
    )
}

/// The task `id` names.
#[track_caller]
pub(super) fn task(id: &str) -> TaskId {
    id.parse().expect("a task id parses")
}

/// The `(section, detail)` sequence the run reported, as the suites'
/// observer sees it.
pub(super) fn sequence(trace: &Trace) -> Vec<(String, String)> {
    trace
        .records()
        .into_iter()
        .map(|record| (record.section, record.detail))
        .collect()
}

/// A [`RunParams`] under the fixed test inputs.
pub(super) fn test_params() -> RunParams {
    RunParams::new(TEST_SEED, TEST_STARTED_AT)
}

/// Compile-time proof that the public execution types are thread-safe.
const fn _public_execution_types_are_send_sync_static() {
    const fn assert_send_sync_static<T: Send + Sync + 'static>() {}
    assert_send_sync_static::<RunParams>();
    assert_send_sync_static::<RunLimits>();
    assert_send_sync_static::<Result<String, runvil_types::Error>>();
}

/// Parses `md` as the prompt `prompt`.
pub(super) fn parse(md: &str) -> Prompt {
    Prompt::parse(&|_: &str| Ok(md.to_owned()), "prompt").unwrap()
}
