//! Runs Runvil prompts for a Host. This is the one crate a Host depends on.
//!
//! The crate holds three things: the Harness, which runs one prompt for a
//! Host and records the run; the Engine's items a Host reads and builds,
//! such as a [`Prompt`], an [`Error`], the events of a run, and a run's
//! files; and the Plugin contract. Code that steps a run itself, as the
//! Harness does, takes the Engine's stepping items from `runvil-engine`.
//!
//! [`PluginSetBuilder::build`] installs queued Plugins in order and returns a shared
//! set and disposable [`harness::PluginReport`] values. The set owns the
//! loaded Plugins and serves [`PluginSet::help`] before a Host attaches.
//! Each [`HostBuilder::with_plugins`] selects that set for a Host with its
//! own attachments, default [`PromptFinder`] and resource policy. Each
//! execution shares one Plugin run among the Packs of the same Plugin.
//!
//! [`Host::parse`] uses the default finder. [`Host::parse_with`] accepts
//! a request's finder. Both parse the named prompt with every
//! prompt its `prompts:` lists reach, which are the prompts a run of it
//! may execute, and returns it behind an `Arc` that every run of it
//! shares. For each run the launcher builds a [`RunSetup`] with the
//! run's recorder, [`harness::BrokerSource`], and [`harness::Timer`], which also
//! stamps the run's start as a [`Timestamp`], and with its filesystem,
//! model selection, [`RunLimits`], tool-call cap, arguments, whether
//! a user answers it, and the seed and the stops of a run it resumes, and
//! [`Harness::new`] takes the Host, the parsed prompt or a clone of its
//! `Arc`, and that setup.
//! [`Harness::run`] runs the prompt to its end and returns its
//! [`RunReport`]. The run makes its own instance of each Pack it holds
//! and drops the instances when it ends. While the run goes on, the
//! launcher sends its main chain messages and steers it through the
//! [`RunControl`] it took from `Harness::control` before the run started.
//!
//! History can refuse startup before recording begins. Once the recorder
//! opens the run, early cancellation and model lookup failures count as
//! run results, just like final text or an error from the prompt.
//! A recorder or history refusal or a mismatch with the setup's stop
//! notes can interrupt recording. These return `RecorderFailed`, the
//! only error [`Harness::run`] returns. A prompt that fails to parse
//! is the caller's error from [`Host::parse`] and leaves no run record.
//!
//! The crate's `run-prompt` example runs one prompt from start to end.

pub use harness_runner::Harness;
pub use harness_runner::HelpScope;
pub use harness_runner::Host;
pub use harness_runner::HostBuilder;
pub use harness_runner::PluginSet;
pub use harness_runner::PluginSetBuilder;
pub use harness_runner::RunControl;
pub use harness_runner::RunReport;
pub use harness_runner::RunSetup;

/* The Engine's prompts, run limits, and run seed, and the start time a
   run's timer stamps it with, which a prompt reads as `sys.when`.
*/
pub use runvil_engine::Prompt;
pub use runvil_engine::PromptFinder;
pub use runvil_engine::RunLimits;
pub use runvil_engine::RunSeed;
pub use runvil_engine::Timestamp;
pub use runvil_engine::engine_global_docs;
pub use runvil_engine::engine_help;

/* Universal Error types
*/
pub use runvil_engine::Error;
pub use runvil_engine::ErrorCode;
pub use runvil_engine::ErrorFact;
pub use runvil_engine::SourceLoc;

/* Tool descriptions, and the output or error that answers a tool call.
*/
pub use runvil_engine::OutputTrust;
pub use runvil_engine::ToolId;
pub use runvil_engine::ToolInfo;
pub use runvil_engine::ToolOutput;

/* The boxed future that the inference broker, the timer, the recorder,
   and a Pack return.
*/
pub use runvil_engine::BoxFuture;

pub mod harness {
    //! What a Host gives the Harness beside a run's setup, and what the
    //! Harness hands back: the inference broker and the timer a Host
    //! supplies, beside a stock broker for a Host that runs prompts
    //! without a model, the disposable reports a [`crate::PluginSet`]
    //! builder returns for each installation step,
    //! the function that inserts the library Plugins of a directory into
    //! a Pack registry apart from a `Host`,
    //! and the recorder that receives every effect, answer, and event of
    //! a run, an event as its record and as the event itself, a note of
    //! each stop the loop acts on, and the result each run ends with,
    //! beside an in-memory recorder, and three stock prompt finders: one
    //! prompt from text, one from a file, and a set a Host fills from
    //! text, files, and directories.
    //! The loop hands the recorder the note of each stop through
    //! `RunRecorder::record_stop` as a [`StopAt`], whose [`StopCheck`]
    //! says where the loop acted, and a Host that resumes a run passes the
    //! notes back through `RunSetup::stops`.
    //! [`crate::RunSetup::new`] takes the recorder, broker, and timer
    //! as `Arc` handles. A Host can pass `broker.clone()` to share one
    //! configured broker across runs. This constructor takes the run's
    //! [`ModelSelection`] from [`InferenceBroker::model_selection`].
    //! [`crate::RunSetup::restored`] takes a [`BrokerSource`] instead.
    //! With [`BrokerSource::Deferred`], the Harness asks [`LiveServices`]
    //! for the saved model's broker only when a round needs live inference.
    //! A streaming broker sends [`InferenceEvent`] previews to the
    //! [`EventSink`] passed to [`InferenceBroker::infer`]. A Host that sets
    //! [`crate::RunSetup::streaming`] receives each displayable [`Delta`]
    //! of a section's own model rounds with its round, through a [`HostSink`],
    //! which returns at once and never calls into the Harness.
    //! [`HostResources`] supplies JSON values under `vendor/name` names.
    //! A run can replace the Host defaults through [`crate::RunSetup::resources`].
    //! Each live C tool call reads its run's resources when the call
    //! starts and receives the same JSON at every step.

    pub use harness_plugin_loader::Attachment;
    pub use harness_plugin_loader::HostResources;
    pub use harness_plugin_loader::Plugin;
    pub use harness_plugin_loader::PluginInfo;
    pub use harness_plugin_loader::PluginReport;
    pub use harness_plugin_loader::PluginSource;
    pub use harness_plugin_loader::RunHandle;
    pub use harness_plugin_loader::insert_plugin_dir;
    pub use harness_plugin_loader::load_plugin;
    pub use harness_plugin_loader::load_plugin_dir;
    pub use harness_plugin_loader::load_plugin_file;
    pub use harness_runner::BrokerSource;
    pub use harness_runner::FindFilePrompt;
    pub use harness_runner::FindTextPrompt;
    pub use harness_runner::HostSink;
    pub use harness_runner::LiveServices;
    pub use harness_runner::PromptSet;
    pub use harness_runner::Replay;
    pub use harness_runner::RunHistory;
    pub use harness_runner::RunModels;
    pub use harness_runner::performers::Delta;
    pub use harness_runner::performers::EventSink;
    pub use harness_runner::performers::InferenceBroker;
    pub use harness_runner::performers::InferenceEvent;
    pub use harness_runner::performers::ModelSelection;
    pub use harness_runner::performers::OfflineBroker;
    pub use harness_runner::performers::Timer;
    pub use harness_runner::recorder::MemoryRecorder;
    pub use harness_runner::recorder::Record;
    pub use harness_runner::recorder::RecordKind;
    pub use harness_runner::recorder::RunId;
    pub use harness_runner::recorder::RunMeta;
    pub use harness_runner::recorder::RunRecorder;
    pub use harness_runner::recorder::StopAt;
    pub use harness_runner::recorder::StopCheck;
    pub use harness_runner::recorder::make_recorder_error;
}

pub mod plugin {
    //! The Plugin contract: a Pack and the factory that makes each run's
    //! instance of it, the registry a Host's Plugins insert Packs into,
    //! and what a tool call and a
    //! render are lent, the files through which a tool call asks for
    //! file operations among them. A Plugin written against these items
    //! is a function that inserts its Packs into the Host's registry. A
    //! Host queues it with `HostBuilder::with_rust_plugin` or
    //! `PluginSetBuilder::with_rust_plugin`. The builder calls it at
    //! `build` with the registry. The closure supplies the Plugin's
    //! other arguments.

    pub use runvil_plugin::NativePrelude;
    pub use runvil_plugin::Pack;
    pub use runvil_plugin::PackDescriptor;
    pub use runvil_plugin::PackFactory;
    pub use runvil_plugin::PackInfo;
    pub use runvil_plugin::PackRegistry;
    pub use runvil_plugin::RenderContext;
    pub use runvil_plugin::ReplayCall;
    pub use runvil_plugin::ToolContext;
    pub use runvil_plugin::ToolFiles;
}

pub mod effect {
    //! The model round an inference broker answers, and who made a tool
    //! call.

    pub use runvil_engine::effect::Effect;
    pub use runvil_engine::effect::EffectAnswer;
    pub use runvil_engine::effect::EffectId;
    pub use runvil_engine::effect::PackToolSets;
    pub use runvil_engine::effect::Round;
    pub use runvil_engine::effect::ToolCallOrigin;
    pub use runvil_engine::effect::ToolCaller;
    pub use runvil_engine::effect::VfsAsker;
    pub use runvil_engine::effect::VfsReceipt;
}

pub mod event {
    //! The events a run reports. The run's recorder is handed each one
    //! with its record, to log it and to show the run's progress.

    pub use runvil_engine::event::Event;
    pub use runvil_engine::event::ReplyOrigin;
}

pub mod ids {
    //! Task, chain, and round ids, and the provenance that orders a run's
    //! records.

    pub use runvil_engine::ids::AbandonReason;
    pub use runvil_engine::ids::ChainId;
    pub use runvil_engine::ids::Provenance;
    pub use runvil_engine::ids::RoundId;
    pub use runvil_engine::ids::TaskId;
}

pub mod model {
    //! Model descriptions and catalogs, the models a prompt's roles are
    //! bound to, and the request and ordered output of a model round.

    pub use runvil_engine::model::ArgumentNames;
    pub use runvil_engine::model::Block;
    pub use runvil_engine::model::BlockIndex;
    pub use runvil_engine::model::BlockKind;
    pub use runvil_engine::model::BlockType;
    pub use runvil_engine::model::Citation;
    pub use runvil_engine::model::ContextKind;
    pub use runvil_engine::model::ControlSupport;
    pub use runvil_engine::model::Document;
    pub use runvil_engine::model::Effort;
    pub use runvil_engine::model::Executor;
    pub use runvil_engine::model::Image;
    pub use runvil_engine::model::InferenceOptions;
    pub use runvil_engine::model::InferenceRequest;
    pub use runvil_engine::model::InferenceResponse;
    pub use runvil_engine::model::Message;
    pub use runvil_engine::model::ModelBinding;
    pub use runvil_engine::model::ModelCatalog;
    pub use runvil_engine::model::ModelControls;
    pub use runvil_engine::model::ModelId;
    pub use runvil_engine::model::ModelInfo;
    pub use runvil_engine::model::ModelInvocation;
    pub use runvil_engine::model::ModelKind;
    pub use runvil_engine::model::ModelRole;
    pub use runvil_engine::model::ProviderData;
    pub use runvil_engine::model::RawExchange;
    pub use runvil_engine::model::ResultPart;
    pub use runvil_engine::model::Role;
    pub use runvil_engine::model::StopReason;
    pub use runvil_engine::model::Temperature;
    pub use runvil_engine::model::Thinking;
    pub use runvil_engine::model::ThinkingMode;
    pub use runvil_engine::model::ThinkingOn;
    pub use runvil_engine::model::ToolArguments;
    pub use runvil_engine::model::ToolCall;
    pub use runvil_engine::model::ToolDefinition;
    pub use runvil_engine::model::ToolResult;
    pub use runvil_engine::model::make_context_overflow_error;
    pub use runvil_engine::model::phrase;
}

pub mod packs {
    //! Pack ids, the `uses:` entries that declare Packs, and the global
    //! names a Pack's Lua prelude may define.

    pub use runvil_engine::packs::GlobalName;
    pub use runvil_engine::packs::PackId;
    pub use runvil_engine::packs::PackRef;
}

pub mod prompt {
    //! What a prompt's frontmatter declares: its title, its Packs,
    //! arguments, model roles, behavior hints for a Host that publishes it
    //! as a tool, and the prompts it lists, which its Lua may run with
    //! `execute`.

    pub use runvil_engine::prompt::Frontmatter;
    pub use runvil_engine::prompt::RoleRequirements;
}

pub mod vfs {
    //! A run's files: the handle to the virtual filesystem a Host gives
    //! each run for its tool calls, real directories among its mounts,
    //! the policy that decides what those calls may change, the access
    //! through which a Host reads and writes those files itself, the
    //! file operations as values that a tool call asks for and an access
    //! performs, and the origin each file operation carries to say who
    //! asked for it. No store of a run is part of that filesystem: each
    //! run has an empty store of its own, and one more for each prompt
    //! it executes, which a Host neither fills nor reads.

    pub use runvil_engine::vfs::Access;
    pub use runvil_engine::vfs::AcquireContext;
    pub use runvil_engine::vfs::AllowAll;
    pub use runvil_engine::vfs::Entry;
    pub use runvil_engine::vfs::ExecId;
    pub use runvil_engine::vfs::FileType;
    pub use runvil_engine::vfs::MemoryBackend;
    pub use runvil_engine::vfs::Mode;
    pub use runvil_engine::vfs::ModeHandle;
    pub use runvil_engine::vfs::ModePolicy;
    pub use runvil_engine::vfs::Op;
    pub use runvil_engine::vfs::OpEvent;
    pub use runvil_engine::vfs::Origin;
    pub use runvil_engine::vfs::PathReason;
    pub use runvil_engine::vfs::Policy;
    pub use runvil_engine::vfs::RealBackend;
    pub use runvil_engine::vfs::ScopeHandle;
    pub use runvil_engine::vfs::Stat;
    pub use runvil_engine::vfs::Verdict;
    pub use runvil_engine::vfs::Vfs;
    pub use runvil_engine::vfs::VfsAccess;
    pub use runvil_engine::vfs::VfsError;
    pub use runvil_engine::vfs::VfsOp;
    pub use runvil_engine::vfs::VfsOutcome;
    pub use runvil_engine::vfs::VfsPath;
    pub use runvil_engine::vfs::VfsPathBuf;
    pub use runvil_engine::vfs::VfsRef;
    pub use runvil_engine::vfs::VfsRefBuilder;
    pub use runvil_engine::vfs::Writability;
    pub use runvil_engine::vfs::canonical_range_reason;
    pub use runvil_engine::vfs::validate_store_path;
}

pub mod metrics {
    //! The token counts and timings of a model call.

    pub use runvil_engine::metrics::CallMetrics;
    pub use runvil_engine::metrics::ClientTiming;
    pub use runvil_engine::metrics::LlamaTimings;
    pub use runvil_engine::metrics::ToolCallEvent;
    pub use runvil_engine::metrics::Usage;
    pub use runvil_engine::metrics::VllmMetrics;
}
