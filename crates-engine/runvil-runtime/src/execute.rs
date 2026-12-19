//! Section lifecycle execution and fall-through.
//!
//! The public design - the section walk, the caller's step loop, reporting,
//! tool binding, and running without a runtime - is documented on the
//! `runvil-engine` facade's crate page and its role modules.
//!
//! # Module layout
//!
//! - `context` - the ambient run state: the run-wide `SharedState`, the
//!   `PromptState` of each prompt the run holds, each chain's
//!   `ChainState`, the model role fill, and the startup requirements check.
//! - `params` - the public [`RunParams`], which carries the caller's
//!   role map for the five model roles, and [`RunLimits`]; installing
//!   Packs and taking each run's catalog from them is the Harness's job.
//! - `run` - the boundary with the caller: the `Run` state machine with its
//!   `step` and `resume`, the `Step` it returns, [`perform_vfs_op`], and the
//!   effect vocabulary (the `Effect` a leaf arm issues, its JSON record, and
//!   the `EffectAnswer` the caller returns).
//! - `scheduler` - the chain scheduler driving the coroutine protocol:
//!   the root walk, call chains, executed prompts, fanout, and the `chat`
//!   and `tool_call` rounds that `models.loop` yields over the section's
//!   `messages`.
//! - `scope` - the merge that builds and checks a section entry's frozen
//!   sets, and the schemas a round projects from its Static Set.
//! - `section_context` - the per-section `SectionContext` frame the
//!   scheduler's chains construct, run, and tear down, including section VM
//!   setup.

pub(crate) mod context;
mod params;
mod run;
pub(crate) mod scheduler;
pub(crate) mod scope;
pub(crate) mod section_context;

// Public API surface.
pub use params::{RunLimits, RunParams};
pub use run::{
    Effect, EffectAnswer, EffectId, IssuedEffect, PackToolSets, Round, Run, Step, ToolCallOrigin,
    ToolCaller, VfsAsker, VfsReceipt, perform_vfs_op,
};

#[cfg(test)]
mod tests;
