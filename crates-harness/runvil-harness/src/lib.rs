//! Runs Runvil prompts for a Host.
//!
//! This crate provides the Harness, the Plugin contract, and the Engine
//! items a Host uses to parse a [`Prompt`], handle events, and access files.
//! Import shared items such as [`runvil_types::Error`],
//! [`runvil_context::InferenceBroker`], and [`runvil_types::ToolDescriptor`]
//! directly from `runvil_types`.
//!
//! [`PluginSetBuilder::build`] installs queued Plugins in order and returns a shared
//! set and disposable [`harness::PluginReport`] values. The set owns the
//! loaded Plugins and [`help()`] renders the manual before a Host attaches.
//! Each [`Host::from_plugins`] selects that set for a Host with its
//! own attachments, default [`PromptFinder`] and resource policy. Each
//! execution shares one Plugin run among the Packs of the same Plugin.
//! A Host owns those attachments. For standalone loading or separate
//! attachments outside the Harness, use the Host facade's `plugins` module.
//!
//! [`Host::parse`] uses the default finder. [`Host::parse_with`] accepts
//! a request's finder. Both parse the named prompt with every
//! prompt its `prompts:` lists reach, which are the prompts a run of it
//! may execute, and returns it behind an `Arc` that every run of it
//! shares. For each run the launcher builds a [`RunSetup`] with the
//! run's recorder, [`harness::BrokerSource`], and [`harness::Timer`], which also
//! stamps the run's start as a [`runvil_types::Timestamp`], and with its filesystem,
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
//! notes can interrupt recording. These return `RecorderFailed`. For a
//! raw prompt, [`Harness::run`] propagates [`Prompt::check_version`]
//! errors before starting history or recording. A prompt that fails to parse
//! is the caller's error from [`Host::parse`] and leaves no run record.
//!
//! The crate's `run-prompt` example runs one prompt from start to end.

pub use harness_runner::FileSource;
pub use harness_runner::Harness;
pub use harness_runner::HelpPage;
pub use harness_runner::HelpPages;
pub use harness_runner::HelpScope;
pub use harness_runner::Host;
pub use harness_runner::HostBuilder;
pub use harness_runner::RunControl;
pub use harness_runner::RunReport;
pub use harness_runner::RunSetup;
pub use harness_runner::SharedHostBuilder;
pub use harness_runner::ToolReviewer;
pub use harness_runner::ToolSink;
pub use harness_runner::help;
pub use harness_runner::help_with_pages;
pub use host_plugins::PluginSet;
pub use host_plugins::PluginSetBuilder;

// The Engine's prompts, help, run limits, and run seed.
pub use runvil_engine::Prompt;
pub use runvil_engine::PromptFinder;
pub use runvil_engine::RunLimits;
pub use runvil_engine::RunSeed;
pub use runvil_engine::engine_global_docs;
pub use runvil_engine::engine_help;

pub mod harness {
    //! Services and records a Host uses to run a prompt. A Host supplies
    //! a timer, recorder, and broker. For prompts that run without a model,
    //! use [`runvil_context::OfflineBroker`].
    //!
    //! [`RunRecorder`] receives borrowed records for effects, answers and events,
    //! each stop the loop acts on, and the final result. [`MemoryRecorder`] keeps
    //! these in memory. Recording and [`RunHistory::prepared`] run synchronously
    //! on the thread driving the Harness. The Host chooses that thread.
    //! The loop hands the recorder the note of each stop through
    //! `RunRecorder::record_stop` as a [`StopAt`], whose [`StopCheck`]
    //! says where the loop acted, and a Host that resumes a run passes the
    //! notes back through `RunSetup::stops`.
    //! [`crate::RunSetup::new`] takes the recorder, broker, and timer
    //! as `Arc` handles. A Host can pass `broker.clone()` to share one
    //! configured broker across runs. This constructor takes the run's
    //! [`runvil_types::ModelSelection`] from [`runvil_context::InferenceBroker::model_selection`].
    //! [`crate::RunSetup::restored`] takes a [`Recording`] paired with its history
    //! and a [`BrokerSource`]. Deferred startup requires saved Pack preparation.
    //! Use [`crate::RunSetup::observe`] to display accepted records and borrowed
    //! events, with [`DiscardRecorder`] when the Host needs only notifications.
    //! [`CancelAt`] counts completed checks, including zero, separately from stops.
    //! With [`BrokerSource::Deferred`], the Harness prepares one broker and
    //! catalog after replay, before dispatching live model work. Runs that
    //! only replay or use local tools skip discovery. A setup failure ends
    //! the run before inference and appears in [`crate::RunReport::result`].
    //! A streaming broker sends [`runvil_types::StreamEvent`] previews to the
    //! [`runvil_types::StreamEventSink`] passed to [`runvil_context::InferenceBroker::infer`].
    //! A Host that sets [`crate::RunSetup::streaming`] receives each displayable
    //! [`runvil_types::StreamDelta`] of a section's own model rounds with its
    //! round, through a [`HostSink`] that returns at once and never calls into
    //! the Harness.
    //! [`HostResources`] supplies JSON values under `vendor/name` names.
    //! A run can replace the Host defaults through [`crate::RunSetup::resources`].
    //! Each live C tool call reads its run's resources when the call
    //! starts and receives the same JSON at every step.

    pub use harness_runner::BrokerSource;
    pub use harness_runner::FindFilePrompt;
    pub use harness_runner::FindTextPrompt;
    pub use harness_runner::HostSink;
    pub use harness_runner::LiveServices;
    pub use harness_runner::PromptSet;
    pub use harness_runner::Replay;
    pub use harness_runner::RunHistory;
    pub use harness_runner::RunModels;
    pub use harness_runner::performers::Timer;
    pub use harness_runner::recorder::CancelAt;
    pub use harness_runner::recorder::DiscardRecorder;
    pub use harness_runner::recorder::FileObservation;
    pub use harness_runner::recorder::MemoryRecorder;
    pub use harness_runner::recorder::Record;
    pub use harness_runner::recorder::RecordDetail;
    pub use harness_runner::recorder::RecordKind;
    pub use harness_runner::recorder::RecordObserver;
    pub use harness_runner::recorder::Recording;
    pub use harness_runner::recorder::RunId;
    pub use harness_runner::recorder::RunMeta;
    pub use harness_runner::recorder::RunRecorder;
    pub use harness_runner::recorder::StopAt;
    pub use harness_runner::recorder::StopCheck;
    pub use harness_runner::recorder::make_recorder_error;
    pub use host_plugins::AttachedPlugins;
    pub use host_plugins::Attachment;
    pub use host_plugins::HostResources;
    pub use host_plugins::PackCatalog;
    pub use host_plugins::Plugin;
    pub use host_plugins::PluginInfo;
    pub use host_plugins::PluginReport;
    pub use host_plugins::PluginRun;
    pub use host_plugins::PluginSource;
    pub use host_plugins::RunHandle;
}

pub mod plugin {
    //! Runtime Pack instances, descriptors and per-call contexts. Author Plugins with the SDK.

    pub use runvil_plugin::Approval;
    pub use runvil_plugin::NativePrelude;
    pub use runvil_plugin::Pack;
    pub use runvil_plugin::PackDescriptor;
    pub use runvil_plugin::PermissionRequest;
    pub use runvil_plugin::RenderContext;
    pub use runvil_plugin::ReplayCall;
    pub use runvil_plugin::ToolContext;
    pub use runvil_plugin::ToolFiles;
}

pub mod effect {
    //! Effects the Engine issues, their answers, and who made a tool call.

    pub use runvil_engine::effect::Effect;
    pub use runvil_engine::effect::EffectAnswer;
    pub use runvil_engine::effect::EffectId;
    pub use runvil_engine::effect::ModelQuery;
    pub use runvil_engine::effect::ModelQueryAnswer;
    pub use runvil_engine::effect::ModelTarget;
    pub use runvil_engine::effect::PackToolSets;
    pub use runvil_engine::effect::VfsAsker;
    pub use runvil_engine::effect::VfsReceipt;
}

pub mod event {
    //! The events a run reports. The run's recorder is handed each one
    //! with its record, to log it and to show the run's progress.

    pub use runvil_engine::event::Event;
}

pub mod ids {
    //! Task and chain ids, and the provenance that orders a run's
    //! records.

    pub use runvil_engine::ids::AbandonReason;
    pub use runvil_engine::ids::ChainId;
    pub use runvil_engine::ids::Provenance;
    pub use runvil_engine::ids::TaskId;
}

pub mod packs {
    //! The `uses:` entries that declare Packs.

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
    pub use runvil_engine::vfs::validate_store_path;
}

pub mod metrics {
    //! Tool call events. For model usage and timing, see [`runvil_types::InferenceMetrics`].

    pub use runvil_engine::metrics::ToolCallEvent;
}
