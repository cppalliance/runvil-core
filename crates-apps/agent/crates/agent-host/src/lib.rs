//! Headless Runvil execution host for running, checking, recording, and
//! replaying prompts.
//!
//! ## Invariants
//!
//! - Depends on zero workspace crates and never imports `clap` or CLI output
//!   presentation modules.
//! - Every engine, prompt, plugin, argument, trace, and client failure retains
//!   its [`runvil_types::Error`] and model-facing `Error::prose` text.

mod args;
mod catalog;
mod diagnostics;
mod discovery;
mod inspect;
mod plugins;
mod progress;
mod prompts;
mod redact;
mod runner;
mod sys;
mod trace;
mod version;

pub use crate::args::InputSource;
pub use crate::catalog::Operation;
pub use crate::catalog::OperationOption;
pub use crate::catalog::OptionKind;
pub use crate::catalog::normalize_roles;
pub use crate::catalog::operation;
pub use crate::catalog::operations;
pub use crate::diagnostics::Diagnostic;
pub use crate::diagnostics::ExitKind;
pub use crate::diagnostics::SourceSpan;
pub use crate::inspect::InspectKind;
pub use crate::inspect::InspectQuery;
pub use crate::inspect::InspectReport;
pub use crate::inspect::export_recording;
pub use crate::inspect::inspect_recording;
pub use crate::inspect::inspect_run_json;
pub use crate::inspect::list_runs;
pub use crate::inspect::list_runs_json;
pub use crate::plugins::PluginOptions;
pub use crate::progress::ProgressSnapshot;
pub use crate::progress::RunCancel;
pub use crate::progress::RunProgress;
pub use crate::redact::Redactor;
pub use crate::runner::DescribeRequest;
pub use crate::runner::DescribedCapability;
pub use crate::runner::DescribedLocation;
pub use crate::runner::DescribedModelRole;
pub use crate::runner::FileGrants;
pub use crate::runner::HostError;
pub use crate::runner::HostFailure;
pub use crate::runner::JournalOptions;
pub use crate::runner::ModelOptions;
pub use crate::runner::Origin;
pub use crate::runner::ProbeConsent;
pub use crate::runner::PromptAnnotations;
pub use crate::runner::PromptSignature;
pub use crate::runner::PublishedPrompt;
pub use crate::runner::ReplaySpec;
pub use crate::runner::RoleAssignment;
pub use crate::runner::RoleBindingSpec;
pub use crate::runner::RunOutcome;
pub use crate::runner::RunRequest;
pub use crate::runner::SharedRuntime;
pub use crate::runner::Startup;
pub use crate::runner::ToolProbeOutcome;
pub use crate::runner::ToolProbeReport;
pub use crate::runner::Workspace;
pub use crate::runner::WorkspaceInfo;
pub use crate::runner::active_tool_probes;
pub use crate::runner::configured_journal_path;
pub use crate::runner::describe_prompt;
pub use crate::runner::execute;
pub use crate::runner::execute_shared;
pub use crate::runner::gateway_probe_tools;
pub use crate::runner::render_help;
pub use crate::runner::render_help_with_pages;
pub use crate::runner::resolve_journal_path;
pub use crate::runner::shutdown_probes;
pub use crate::trace::TraceTarget;
pub use crate::version::BUILD_COMMIT;
pub use crate::version::BUILT_AT;
pub use crate::version::DISPLAY_VERSION;
