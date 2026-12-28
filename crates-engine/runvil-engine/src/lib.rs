//! Parses Runvil prompt files and runs them, leaving their outside work
//! to the caller. Import shared values such as [`runvil_types::ModelId`]
//! and [`runvil_types::ToolDescriptor`] directly from `runvil_types`.
//!
//! A [`Prompt`] is a parsed prompt file, with every prompt its `prompts:`
//! lists reach. A [`Run`] executes one prompt, whose Lua may run each
//! prompt it lists with `execute`, inside the same run.
//!
//! [`Run::step`] lists only newly issued effects in [`Step::Pending`].
//! The caller tracks outstanding effects by id and answers each exactly
//! once through [`Run::resume`], in any order. After a partial answer the
//! next step can list zero effects while earlier ones are still outstanding.
//! `withdrawn` names effects whose answers the run will discard, even
//! effects issued in the same step; during normal execution each id appears
//! once, and the step that decides the run re-lists every still-unanswered
//! effect (earlier withdrawals included). Answer skipped or aborted work with
//! [`effect::EffectAnswer::Dropped`]. Answering a non-withdrawn awaited effect
//! with `Dropped` resumes its chain with `ErrorCode::Canceled`, which Lua
//! `pcall` can catch while the cancel handle stays clear. Wrong variants,
//! `Vfs` / `VfsReceipt` mismatches, unknown ids, and duplicate answers end
//! the run with `ErrorCode::Internal`. Calling `step` again after `Step::Done`
//! returns `Step::Done` with `ErrorCode::Internal`; `resume`, `deliver`, and
//! `request_file` become no-ops after `Step::Done`.
//! A tool whose call is open asks the caller for each file operation it
//! needs, and the caller reports the request with [`Run::request_file`],
//! which returns the `EffectId` that the next step emits.
//! `survives_stop` on [`effect::Effect::ToolCall`] guides caller-driven
//! cooperative stops; canceling through [`cancel::CancelHandle`] tears down
//! every chain and withdraws every outstanding effect, including calls marked
//! `survives_stop`.
//!
//! `waiting_for_input` means the main chain waits in `tasks.receive()`.
//! [`Run::deliver`] or cancellation can wake it. Other tasks can still
//! make progress as the caller answers their effects.
//! The run ends at [`Step::Done`] with its result: the final text, or the
//! [`Error`](runvil_types::Error) that ended it. A cancel is the error whose code
//! is [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled).
//! A task can issue 4,294,967,295 events and effects combined. The next
//! request ends the run with [`StampLimitExceeded`](runvil_types::ErrorCode::StampLimitExceeded).
//! The root reports one failure and no more keys are issued. The caller
//! still answers outstanding effects, including withdrawals.
//! The caller makes a run's [`RunParams`] from its [`RunSeed`] and its
//! start time, a [`Timestamp`](runvil_types::Timestamp), which a prompt reads as `sys.when`.
//! The first step checks the versions of the prompt and its linked prompts,
//! then the arguments, then requirements. A failed check can return
//! [`Step::Done`] before the first event. The Engine checks required Packs
//! by [`PackId`](runvil_types::PackId) when the caller supplies a roster through
//! [`RunParams::with_packs`] (vendor selection against `uses:` belongs to the
//! caller before building the roster; omitting the roster skips declared-Pack
//! checks, while passing an empty roster marks every declared Pack missing),
//! and model requirements on fresh runs when the role map is nonempty.
//! Such a map must include `default`. Playback checks current models when
//! binding live work. Reserved Pack ids (`adhoc`, `dynamic`, and `engine`)
//! in the tool catalog or roster also count as gaps.
//! [`ErrorCode::RequirementsUnmet`](runvil_types::ErrorCode::RequirementsUnmet) reports the gaps together.
//!
//! The crate's `greeter` example is the loop for a prompt that never waits on
//! a message, so it takes no `waiting_for_input` arm.

pub use runvil_engine_types::seed::RunSeed;
pub use runvil_engine_types::tools::ToolCatalog;
pub use runvil_lua::estimate_tokens;
pub use runvil_prompt::Prompt;
pub use runvil_prompt::PromptFinder;
pub use runvil_prompt::engine_global_docs;
pub use runvil_prompt::engine_help;
pub use runvil_runtime::Run;
pub use runvil_runtime::RunLimits;
pub use runvil_runtime::RunParams;
pub use runvil_runtime::Step;

pub mod effect {
    //! The outside work a run asks for, the answers it takes back, and the
    //! records a run log stores for both.

    pub use runvil_runtime::Effect;
    pub use runvil_runtime::EffectAnswer;
    pub use runvil_runtime::EffectId;
    pub use runvil_runtime::IssuedEffect;
    pub use runvil_runtime::PackToolSets;
    pub use runvil_runtime::VfsAsker;
    pub use runvil_runtime::VfsReceipt;
}

pub mod event {
    //! The events a run reports for the caller to log.

    pub use runvil_engine_types::event::Event;
}

pub mod ids {
    //! Task and chain ids, and the provenance that orders a run's records.

    pub use runvil_engine_types::ids::AbandonReason;
    pub use runvil_engine_types::ids::ChainId;
    pub use runvil_engine_types::ids::Provenance;
    pub use runvil_engine_types::ids::TaskId;
}

pub mod packs {
    //! The `uses:` entries that declare Packs, how each Pack
    //! stands in a run's roster, and the Lua preludes Packs add to a run.

    pub use runvil_engine_types::packs::PackRef;
    pub use runvil_engine_types::packs::Prelude;
    pub use runvil_lua::RosterEntry;
    pub use runvil_prelude::NativePrelude;
}

pub mod prompt {
    //! What a prompt's frontmatter declares: its title, its Packs,
    //! arguments, model roles, behavior hints for publishing it as a tool,
    //! and the prompts it lists, which its Lua may run with `execute`.

    pub use runvil_prompt::Frontmatter;
    pub use runvil_prompt::RoleRequirements;
}

pub mod vfs {
    //! A run's files: the virtual filesystem the caller gives a run for
    //! its tool calls, the policy that decides what they may change, the
    //! file operations as values with what each returns, and the run's
    //! own stores, the one a run starts with and one for each prompt it
    //! executes, which sit outside that filesystem and which the caller
    //! reaches only through the view of a store effect.

    pub use runvil_vfs::Access;
    pub use runvil_vfs::AcquireContext;
    pub use runvil_vfs::AllowAll;
    pub use runvil_vfs::Entry;
    pub use runvil_vfs::ExecId;
    pub use runvil_vfs::FileType;
    pub use runvil_vfs::MemoryBackend;
    pub use runvil_vfs::Mode;
    pub use runvil_vfs::ModeHandle;
    pub use runvil_vfs::ModePolicy;
    pub use runvil_vfs::Op;
    pub use runvil_vfs::OpEvent;
    pub use runvil_vfs::Origin;
    pub use runvil_vfs::PathReason;
    pub use runvil_vfs::Policy;
    pub use runvil_vfs::RealBackend;
    pub use runvil_vfs::Stat;
    pub use runvil_vfs::Verdict;
    pub use runvil_vfs::Vfs;
    pub use runvil_vfs::VfsAccess;
    pub use runvil_vfs::VfsError;
    pub use runvil_vfs::VfsOp;
    pub use runvil_vfs::VfsOutcome;
    pub use runvil_vfs::VfsPath;
    pub use runvil_vfs::VfsPathBuf;
    pub use runvil_vfs::VfsRef;
    pub use runvil_vfs::VfsRefBuilder;
    pub use runvil_vfs::Writability;
    pub use runvil_vfs::validate_store_path;
}

pub mod cancel {
    //! Cancel handles that stop runs and tasks from any thread.

    pub use runvil_engine_types::cancel::CancelHandle;
    pub use runvil_engine_types::cancel::Canceled;
}

pub mod metrics {
    //! The tool calls a run reports alongside [`runvil_types::InferenceMetrics`].

    pub use runvil_engine_types::metrics::ToolCallEvent;
}

pub mod markdown {
    //! Markdown helpers shared with the Harness.

    pub use runvil_markdown::write_shifted;
}
