//! Parses Runvil prompt files and runs them, leaving their outside work
//! to the caller.
//!
//! A [`Prompt`] is a parsed prompt file, with every prompt its `prompts:`
//! lists reach. A [`Run`] executes one prompt, whose Lua may run each
//! prompt it lists with `execute`, inside the same run.
//!
//! [`Run::step`] lists only newly issued effects in [`Step::Pending`].
//! The caller tracks outstanding effects by id and answers each exactly
//! once through [`Run::resume`]. After a partial answer the next step
//! can list zero effects while earlier ones are still outstanding.
//! `withdrawn` names effects whose answers the run will discard, even
//! effects issued in the same step. Answer skipped or aborted work with
//! [`effect::EffectAnswer::Dropped`].
//! A tool whose call is open asks the caller for each file operation it
//! needs, and the caller reports the request with [`Run::request_file`],
//! so the run issues that operation as an effect too.
//!
//! `waiting_for_input` means the main chain waits in `tasks.receive()`.
//! [`Run::deliver`] or cancellation can wake it. Other tasks can still
//! make progress as the caller answers their effects.
//! The run ends at [`Step::Done`] with its result: the final text, or the
//! [`Error`] that ended it. A cancel is the error whose code
//! is [`ErrorCode::Canceled`].
//! The caller makes a run's [`RunParams`] from its [`RunSeed`] and its
//! start time, a [`Timestamp`], which a prompt reads as `sys.when`.
//! The first step checks the versions of the prompt and its linked prompts,
//! then the arguments, then requirements. A failed check can return
//! [`Step::Done`] before the first event. The Engine checks required Packs
//! when the caller supplies a roster through [`RunParams::with_packs`],
//! and model requirements when the role map is nonempty. Such a map must
//! include `default`. Reserved Pack ids in the tool catalog or roster also
//! count as gaps. [`ErrorCode::RequirementsUnmet`] reports the gaps together.
//!
//! The crate's `greeter` example is the loop for a prompt that never waits on
//! a message, so it takes no `waiting_for_input` arm.

pub use runvil_engine_types::seed::RunSeed;
pub use runvil_engine_types::timestamp::Timestamp;
pub use runvil_prompt::Prompt;
pub use runvil_prompt::PromptFinder;
pub use runvil_prompt::engine_global_docs;
pub use runvil_prompt::engine_help;
pub use runvil_runtime::Run;
pub use runvil_runtime::RunLimits;
pub use runvil_runtime::RunParams;
pub use runvil_runtime::Step;

/* Universal Error types
*/
pub use runvil_types::Error;
pub use runvil_types::ErrorCode;
pub use runvil_types::ErrorFact;
pub use runvil_types::SourceLoc;

/* Tool descriptions and catalogs, and the output or error that answers
   a tool call.
*/
pub use runvil_engine_types::tools::OutputTrust;
pub use runvil_engine_types::tools::ToolCatalog;
pub use runvil_engine_types::tools::ToolId;
pub use runvil_engine_types::tools::ToolOutput;
pub use runvil_types::ToolInfo;

/* The boxed future a trait method returns where the trait is used as a
   trait object.
*/
pub use runvil_types::BoxFuture;

pub mod effect {
    //! The outside work a run asks for, the answers it takes back, and the
    //! records a run log stores for both.

    pub use runvil_engine_types::tools::ToolCallOrigin;
    pub use runvil_engine_types::tools::ToolCaller;
    pub use runvil_runtime::Effect;
    pub use runvil_runtime::EffectAnswer;
    pub use runvil_runtime::EffectId;
    pub use runvil_runtime::IssuedEffect;
    pub use runvil_runtime::PackToolSets;
    pub use runvil_runtime::VfsAsker;
    pub use runvil_runtime::VfsReceipt;
    pub use runvil_types::Round;
}

pub mod event {
    //! The events a run reports for the caller to log.

    pub use runvil_engine_types::event::Event;
    pub use runvil_types::ReplyOrigin;
}

pub mod ids {
    //! Task, chain, and round ids, and the provenance that orders a run's
    //! records.

    pub use runvil_engine_types::ids::AbandonReason;
    pub use runvil_engine_types::ids::ChainId;
    pub use runvil_engine_types::ids::Provenance;
    pub use runvil_engine_types::ids::TaskId;
    pub use runvil_types::RoundId;
}

pub mod model {
    //! Model descriptions and catalogs, the models a prompt's roles are
    //! bound to, and the request and ordered output of a model round.

    pub use runvil_types::ArgumentNames;
    pub use runvil_types::Block;
    pub use runvil_types::BlockIndex;
    pub use runvil_types::BlockKind;
    pub use runvil_types::BlockType;
    pub use runvil_types::Citation;
    pub use runvil_types::ContextKind;
    pub use runvil_types::ControlSupport;
    pub use runvil_types::Document;
    pub use runvil_types::Effort;
    pub use runvil_types::Executor;
    pub use runvil_types::Image;
    pub use runvil_types::InferenceOptions;
    pub use runvil_types::InferenceRequest;
    pub use runvil_types::InferenceResponse;
    pub use runvil_types::Message;
    pub use runvil_types::ModelBinding;
    pub use runvil_types::ModelCatalog;
    pub use runvil_types::ModelControls;
    pub use runvil_types::ModelId;
    pub use runvil_types::ModelInfo;
    pub use runvil_types::ModelInvocation;
    pub use runvil_types::ModelKind;
    pub use runvil_types::ModelRole;
    pub use runvil_types::ProviderData;
    pub use runvil_types::RawExchange;
    pub use runvil_types::ResultPart;
    pub use runvil_types::Role;
    pub use runvil_types::StopReason;
    pub use runvil_types::Temperature;
    pub use runvil_types::Thinking;
    pub use runvil_types::ThinkingMode;
    pub use runvil_types::ThinkingOn;
    pub use runvil_types::ToolArguments;
    pub use runvil_types::ToolCall;
    pub use runvil_types::ToolDefinition;
    pub use runvil_types::ToolResult;
    pub use runvil_types::make_context_overflow_error;
    pub use runvil_types::phrase;
}

pub mod packs {
    //! Pack ids, the `uses:` entries that declare Packs, how each Pack
    //! stands in a run's roster, the Lua preludes Packs add to a run, and
    //! the global names those preludes may define.

    pub use runvil_engine_types::names::GlobalName;
    pub use runvil_engine_types::packs::PackId;
    pub use runvil_engine_types::packs::PackRef;
    pub use runvil_engine_types::packs::Prelude;
    pub use runvil_lua::RosterEntry;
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

    pub use runvil_lua::make_store_error;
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
    pub use runvil_vfs::ScopeHandle;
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
    pub use runvil_vfs::canonical_range_reason;
    pub use runvil_vfs::validate_store_path;
}

pub mod cancel {
    //! Cancel handles that stop runs and tasks from any thread.

    pub use runvil_engine_types::cancel::CancelHandle;
    pub use runvil_engine_types::cancel::Canceled;
}

pub mod metrics {
    //! The token counts and timings of a model call.

    pub use runvil_engine_types::metrics::ToolCallEvent;
    pub use runvil_types::CallMetrics;
    pub use runvil_types::ClientTiming;
    pub use runvil_types::LlamaTimings;
    pub use runvil_types::Usage;
    pub use runvil_types::VllmMetrics;
}

pub mod markdown {
    //! Markdown helpers shared with the Harness.

    pub use runvil_markdown::write_shifted;
}
