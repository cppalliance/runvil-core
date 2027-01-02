//! Parses Runvil prompt files and steps them through a deterministic run state
//! machine while leaving all outside work to the caller. This crate is the
//! public Engine facade: it re-exports the prompt parser, run executor, and
//! role-specific support modules without owning execution logic, performing
//! I/O, or re-exporting shared vocabulary.
//!
//! ## Where to Reach
//!
//! - Use `runvil-engine` when calling into the Engine from outside to parse a
//!   [`Prompt`], run it with [`Run`], and handle its effects and events.
//! - Import shared values such as [`runvil_types::ModelId`],
//!   [`runvil_types::ToolDescriptor`], [`runvil_types::Error`],
//!   [`runvil_types::ErrorCode`], [`runvil_types::PackId`],
//!   [`runvil_types::Timestamp`], and [`runvil_types::InferenceMetrics`]
//!   directly from `runvil_types`.
//! - Pick `runvil-vfs` for the underlying filesystem machinery and in-memory
//!   `Store`.
//!
//! Role modules group the facade's supporting types: [`effect`] for external
//! work and answers, [`event`] for emitted records, [`ids`] for task/chain IDs
//! and provenance, [`packs`] for `uses:` declarations and preludes, [`prompt`]
//! for frontmatter metadata, [`vfs`] for filesystem access and operations,
//! [`cancel`] for cancellation handles, [`metrics`] for requested tool-call
//! records, and [`markdown`] for heading-shifting output.
//!
//! ## Ordinary Loop
//!
//! A [`Prompt`] is a parsed prompt file together with every prompt its
//! `prompts:` lists reach. Construct [`RunParams`] from a [`RunSeed`] and start
//! [`Timestamp`](runvil_types::Timestamp) (rendered as `sys.when` in each
//! section), pass them with an `Arc<Prompt>` and JSON argument object string to
//! [`Run::new`], then loop on [`Run::step`] until [`Step::Done`]. This loop
//! handles live work synchronously:
//!
//! ```text
//! loop:
//!   match run.step():
//!     Step::Pending { effects, events, withdrawn, waiting_for_input }:
//!       record events and original effects
//!       for id in withdrawn:
//!         skip or abort work, record the drop and call run.resume(id, EffectAnswer::Dropped)
//!       for issued in effects where issued.id() not in withdrawn:
//!         (id, provenance, work) = run.prepare_live(issued)?.into_parts()
//!         answer = match work:
//!           LiveWork::Answer(answer): answer
//!           other: perform(other)
//!         record answer under provenance
//!         run.resume(id, answer)
//!       if waiting_for_input: call deliver(next_message) or cancel
//!     Step::Done { result, events, unread }:
//!       record events
//!       return result (and any unread messages)
//! ```
//!
//! During replay, compare the original effects with the recording, apply
//! recorded controls at their checkpoints and pass recorded answers straight
//! to [`Run::resume`]. Once replay verifies, record and apply any new controls,
//! including catalog changes via [`Run::set_models`]. With the latest catalog
//! in place, call [`Run::prepare_live`] for each unanswered, non-withdrawn
//! effect, even when the catalogs compare equal.
//!
//! The crate's `greeter` example shows this loop for a prompt that never waits
//! on a message, so it ignores `waiting_for_input`.
//!
//! ## Automatic Behavior vs. Caller Duties
//!
//! **Automatic (first step and execution):**
//!
//! - The first [`Run::step`] checks prompt versions (for the root and every
//!   linked prompt), then arguments, then startup requirements. A failed check
//!   can return [`Step::Done`] before the first event (if the cancel handle is
//!   already set, [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled)
//!   replaces the startup error).
//! - Required Packs are checked by [`PackId`](runvil_types::PackId) when the
//!   caller supplies a roster via [`RunParams::with_packs`]. Omitting the
//!   roster skips declared-Pack checks, whereas passing an empty roster marks
//!   every declared Pack missing. A catalog tool belonging to a Pack marked
//!   unavailable in the roster also fails the first step even when no prompt
//!   declares that Pack, and reserved Pack ids (`adhoc`, `dynamic`, and
//!   `engine`) in either the tool catalog or roster count as gaps.
//! - The first step checks model requirements against the supplied catalog.
//!   Later lookups and rounds use the catalog installed by [`Run::set_models`].
//! - Startup gaps are reported together under
//!   [`ErrorCode::RequirementsUnmet`](runvil_types::ErrorCode::RequirementsUnmet).
//! - The Engine schedules chains deterministically and executes linked
//!   prompts inside the same run. It creates an isolated in-memory store at
//!   run start and one per `execute` prompt.
//! - The Engine derives Lua `store` [`vfs::Access`] views when issuing
//!   [`effect::Effect::Vfs`]. It forks tool-call views when issuing
//!   [`effect::Effect::ToolCall`] and reuses them for [`Run::request_file`].
//!
//! **Caller duties:**
//!
//! - Match each `uses:` entry's vendor to available Packs before building the
//!   roster; in production, the Harness installs Packs, assembles each run's
//!   catalog and roster, and performs yielded effects.
//! - Track every outstanding effect by [`effect::EffectId`] and answer each
//!   exactly once through [`Run::resume`], in any order. [`Run::step`] lists
//!   only newly issued effects in [`Step::Pending`], so after a partial answer
//!   the next step can list zero effects while earlier ones remain open.
//! - Dispatch only the [`effect::LiveWork`] returned by
//!   [`effect::PreparedEffect::into_parts`]. For [`effect::LiveWork::Answer`],
//!   record and resume with the supplied answer without calling a service.
//! - Perform [`effect::LiveWork::Vfs`] operations using only the supplied
//!   [`vfs::Access`] view without widening or retaining its scope.
//! - When an open [`effect::LiveWork::ToolCall`] needs a file operation, report
//!   it with [`Run::request_file`]. On `Ok(Some(id))`, wait until the next
//!   [`Run::step`] emits the matching [`effect::Effect::Vfs`] (skip preparing
//!   it if that same step withdraws `id`, still answering with
//!   [`effect::EffectAnswer::Dropped`]). Tool-call file requests emit no
//!   event; their effect and [`effect::EffectAnswer::VfsReceipt`] are their
//!   whole report. `request_file` returns `Err(VfsError::PermissionDenied)`
//!   without issuing an effect when a tool with `changes_files` false asks to
//!   mutate files. It returns `Ok(None)` without issuing an effect after
//!   [`Step::Done`], for a withdrawn call, when stamps are exhausted (ending
//!   the run with `StampLimitExceeded` on the next step unless already
//!   decided), or for an unknown, answered, or non-tool-call id (ending the run
//!   with `ErrorCode::Internal` on the next step unless already decided).
//!
//! ## Withdrawal, Drops, Stops, and Input
//!
//! - **`withdrawn`:** Names unanswered effects whose waiting chain stopped
//!   waiting, sorted by [`effect::EffectId`]. An id can appear in both
//!   `effects` and `withdrawn` when the same step issues and then withdraws
//!   it. During normal execution each withdrawn id appears once; on the step
//!   that decides the run's result, every still-unanswered effect (earlier
//!   withdrawals included) is re-listed so the caller can drop all remaining
//!   work. The Engine discards answers to withdrawn effects; answer each with
//!   [`effect::EffectAnswer::Dropped`] so [`Run::step`] can reach
//!   [`Step::Done`].
//! - **`EffectAnswer::Dropped`:** Answering a **non-withdrawn** awaited effect
//!   with [`effect::EffectAnswer::Dropped`] leaves the cancel handle clear and
//!   varies by effect kind: `Chat`, `Render`, `ToolCall`, and
//!   [`effect::VfsAsker::Lua`] file effects resume their waiting chain with
//!   [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled) (which Lua
//!   `pcall` can catch); `Timer` stops the timer task with `Stop::Canceled`
//!   and, when the task was still live and the cancel handle is clear, wakes
//!   the waiting owner with
//!   [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled) (which Lua
//!   `pcall` can catch and which ends the run canceled if uncaught) or,
//!   between join rounds, resumes a queued owner to observe `Stop::Canceled`;
//!   and [`effect::VfsAsker::Tool`] discards the answer and leaves its parent
//!   tool call open.
//! - **`survives_stop` vs. cancellation:** `survives_stop` on
//!   [`effect::LiveWork::ToolCall`] guides caller-driven cooperative stops.
//!   Canceling through [`cancel::CancelHandle`] tears down every chain and
//!   withdraws every outstanding effect, including calls marked
//!   `survives_stop: true`.
//! - **`waiting_for_input`:** True only while the main chain is parked on its
//!   empty inbox in `tasks.receive()`. Only [`Run::deliver`] or canceling
//!   through the run's [`cancel::CancelHandle`] wakes the main chain; other
//!   tasks can still progress as the caller answers their effects.
//!
//! ## Limits, Completion, and Protocol Errors
//!
//! - **Stamp limit:** Each task can issue `4,294,967,295` (`u32::MAX`)
//!   ordinary events and effects combined (`0` through `u32::MAX - 1`). The next
//!   stamp request closes the shared event sink, emits one `Event::RunFailed`
//!   under root task `0` (saturating at `u32::MAX` if root is also full),
//!   issues no more keys, and ends the run with
//!   [`ErrorCode::StampLimitExceeded`](runvil_types::ErrorCode::StampLimitExceeded)
//!   while leaving any caller-held cancel handle clear. The caller still
//!   answers every outstanding effect, including withdrawals.
//! - **Completion:** [`Step::Done`] holds `Ok(text)` for final output (or a
//!   decline reason) or `Err(error)` for the failure that ended the run.
//!   Cancellation reports
//!   [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled). Caller-family
//!   error codes (800 to 899) are remapped to `ErrorCode::Internal` and never
//!   appear here.
//! - **Protocol errors:** Wrong answer variants, `Vfs` / `VfsReceipt`
//!   mismatches, unknown ids, and duplicate answers end the run with
//!   [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal) on the next
//!   [`Run::step`] (unless a result is already decided).
//! - **After [`Step::Done`]:** Calling [`Run::step`] again returns another
//!   [`Step::Done`] with
//!   [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal) and an empty
//!   `unread` list (and no events). [`Run::resume`] becomes a no-op,
//!   [`Run::deliver`] returns `(Vec::new(), None)` and ignores the message, and
//!   [`Run::request_file`] returns `Ok(None)`.

pub use runvil_engine_types::seed::RunSeed;
pub use runvil_engine_types::tools::ToolCatalog;
pub use runvil_prompt::Prompt;
pub use runvil_prompt::PromptFinder;
pub use runvil_prompt::engine_global_docs;
pub use runvil_prompt::engine_help;
pub use runvil_runtime::Run;
pub use runvil_runtime::RunLimits;
pub use runvil_runtime::RunParams;
pub use runvil_runtime::Step;

pub mod effect {
    //! Original requests, prepared live work and caller answers.
    //!
    //! [`Run::step`](super::Run::step) returns [`IssuedEffect`] values. Track
    //! each by [`IssuedEffect::id`] and inspect [`IssuedEffect::provenance`]
    //! and [`IssuedEffect::effect`] for recording or replay. [`Effect::record`]
    //! projects the original request to JSON, even if the live attempt will
    //! use a different model. [`EffectAnswer::record`] projects the answer.
    //!
    //! For live dispatch, pass the issued value to
    //! [`Run::prepare_live`](super::Run::prepare_live). Split the result with
    //! [`PreparedEffect::into_parts`] and match on [`LiveWork`]:
    //!
    //! - [`LiveWork::Chat`] supplies a ready [`runvil_context::InferenceRequest`]
    //!   and the binding to use for the reply's model descriptor.
    //! - [`LiveWork::Render`] supplies the model, entry and offered tools.
    //!   Return the rendered [`PackToolSets`] in the order offered.
    //! - [`LiveWork::Answer`] supplies a local answer. Pass it unchanged to
    //!   [`Run::resume`](super::Run::resume) without performing outside work.
    //!   Lua can catch a rejected Chat. [`EffectAnswer::RenderFailed`] ends the run.
    //! - For [`LiveWork::ToolCall`], report file operations through
    //!   [`Run::request_file`](super::Run::request_file) before returning
    //!   [`EffectAnswer::ToolCall`].
    //! - For [`LiveWork::Vfs`], answer [`VfsAsker::Lua`] with [`EffectAnswer::Vfs`]
    //!   and [`VfsAsker::Tool`] with [`EffectAnswer::VfsReceipt`] using a
    //!   [`VfsReceipt`] of the outcome.
    //! - For [`LiveWork::Timer`], wait for the requested duration before
    //!   returning [`EffectAnswer::Timer`].
    //!
    //! Skip or abort withdrawn work and answer every [`EffectId`] exactly
    //! once. Pick [`event`](super::event) for report-only run logs,
    //! [`metrics`](super::metrics) for unexecuted tool requests emitted by a
    //! model round, or [`vfs`](super::vfs) for filesystem operations and
    //! [`Access`](super::vfs::Access) views.

    pub use runvil_runtime::Effect;
    pub use runvil_runtime::EffectAnswer;
    pub use runvil_runtime::EffectId;
    pub use runvil_runtime::IssuedEffect;
    pub use runvil_runtime::LiveWork;
    pub use runvil_runtime::PackToolSets;
    pub use runvil_runtime::PreparedEffect;
    pub use runvil_runtime::ToolCallRequest;
    pub use runvil_runtime::VfsAsker;
    pub use runvil_runtime::VfsReceipt;
    pub use runvil_runtime::VfsRequest;
}

pub mod event {
    //! Report-only run events returned by [`Run::step`](super::Run::step) and
    //! [`Run::deliver`](super::Run::deliver) for logging, tracing, or UIs.
    //!
    //! Reach for this module to match on [`Event`], serialize or deserialize
    //! recorded JSON event streams (tagged by `kind` in `snake_case`), or index
    //! records by `section` and [`Provenance`](super::ids::Provenance). The
    //! Engine stamps and buffers events automatically, and execution never
    //! reads them back or branches on them: recording every event or dropping
    //! them all leaves outputs, errors, and ordering unchanged. The caller
    //! drains batches from `step` and records `prior_events` before
    //! `inbox_event` when `deliver` returns `Some`.
    //!
    //! Treat event payloads as untrusted before persisting or displaying them.
    //! Pick [`effect`](super::effect) for actionable work the caller must
    //! perform and answer, [`metrics`](super::metrics) for the
    //! [`ToolCallEvent`](super::metrics::ToolCallEvent) carried inside
    //! `Event::AssistantToolCalls`, or [`ids`](super::ids) for parsing and
    //! ordering provenance keys.

    pub use runvil_engine_types::event::Event;
}

pub mod ids {
    //! Deterministic, hierarchical identifiers for chains, tasks, and replay
    //! provenance.
    //!
    //! Reach for this module when keying task tables by [`TaskId`],
    //! distinguishing `execute` stores and chains by [`ChainId`], ordering or
    //! indexing event and effect logs by [`Provenance`], or reporting why a
    //! live task ended via [`AbandonReason`]. [`ChainId`] and [`TaskId`] use
    //! dot-separated decimal `u32` components rooted at `"0"` and are
    //! allocated automatically from per-chain counters, while [`Provenance`]
    //! pairs a [`TaskId`] with a per-task `seq` counter (shared by a `call` or
    //! `execute` child and its caller), so identical inputs produce identical
    //! IDs and replay keys regardless of chain interleaving. Callers parsing
    //! external text validate through `FromStr` or `Deserialize`.
    //!
    //! Pick [`effect::EffectId`](super::effect::EffectId) to match an
    //! in-flight effect answer during one run (it is run-wide and can vary
    //! with interleaving), or [`runvil_types::InferenceRoundId`] to correlate
    //! a model round's effect with its content events.

    pub use runvil_engine_types::ids::AbandonReason;
    pub use runvil_engine_types::ids::ChainId;
    pub use runvil_engine_types::ids::Provenance;
    pub use runvil_engine_types::ids::TaskId;
}

pub mod packs {
    //! Pack declarations from prompt `uses:` lists, roster status entries, and
    //! per-VM preludes.
    //!
    //! Reach for this module when inspecting a prompt's required [`PackRef`]
    //! entries, building the roster passed to
    //! [`RunParams::with_packs`](super::RunParams::with_packs) using
    //! [`RosterEntry`], or supplying Lua/native [`Prelude`] values (including
    //! [`NativePrelude`]) to
    //! [`RunParams::with_preludes`](super::RunParams::with_preludes). The
    //! Engine installs declared Packs' preludes automatically before prompt
    //! blocks run and checks declared Pack ids against any supplied roster on
    //! the first step. The caller matches each [`PackRef`]'s vendor to
    //! available Packs before building the roster; in production, the Harness
    //! installs Packs and assembles the catalog and roster.
    //!
    //! Pick `runvil-types` for [`PackId`](runvil_types::PackId) and
    //! [`ToolId`](runvil_types::ToolId), `runvil-plugin` for the runtime
    //! Plugin/Pack traits, `runvil-plugin-sdk` for authoring Plugins and Packs,
    //! or [`prompt`](super::prompt) for frontmatter metadata beyond `uses:`.

    pub use runvil_engine_types::packs::PackRef;
    pub use runvil_engine_types::packs::Prelude;
    pub use runvil_lua::RosterEntry;
    pub use runvil_prelude::NativePrelude;
}

pub mod prompt {
    //! Parsed frontmatter metadata and per-role model requirements from a
    //! prompt file.
    //!
    //! Reach for this module when inspecting a [`Prompt`](super::Prompt)'s
    //! [`Frontmatter`] (`name`, `title`, `description`, `runvil`,
    //! `max_tool_iterations`, Packs, arguments, model roles, behavior hints
    //! for publishing it as a tool, and linked `prompts:` names) or each
    //! role's [`RoleRequirements`] (`min_context` and `thinking`). The Engine
    //! parses and validates frontmatter automatically during `Prompt::parse`;
    //! the caller reads it to inspect requirements or publish a prompt as a
    //! tool (the Engine ignores `title` and `annotations`).
    //!
    //! Pick the crate root ([`Prompt`](super::Prompt),
    //! [`PromptFinder`](super::PromptFinder), [`engine_help`](super::engine_help),
    //! [`engine_global_docs`](super::engine_global_docs)) to load prompts and
    //! read embedded reference pages, or [`packs`](super::packs) for `uses:`
    //! entries and preludes.

    pub use runvil_prompt::Frontmatter;
    pub use runvil_prompt::ModelCapability;
    pub use runvil_prompt::ModelDeclarationSite;
    pub use runvil_prompt::ModelRequirement;
    pub use runvil_prompt::ModelRequirements;
    pub use runvil_prompt::RoleRequirements;
}

pub mod vfs {
    //! Filesystem mounts, policies, operations, and per-operation access views
    //! for a run.
    //!
    //! Reach for this module when constructing a [`VfsRef`] (via
    //! [`VfsRefBuilder`] with [`MemoryBackend`] or [`RealBackend`]) and
    //! [`Policy`] (such as [`AllowAll`] or [`ModePolicy`] with [`Mode`] and
    //! [`ModeHandle`]) to pass to
    //! [`RunParams::with_vfs`](super::RunParams::with_vfs), when building a
    //! [`VfsOp`] for [`Run::request_file`](super::Run::request_file), or when
    //! executing [`LiveWork::Vfs`](super::effect::LiveWork::Vfs) with
    //! [`Access::perform`] and returning its [`VfsOutcome`] or [`VfsError`].
    //! Run stores (one created at run start and one per `execute` prompt) live
    //! outside the caller's [`VfsRef`] and are intentionally omitted from this
    //! facade. The Engine derives Lua `store` [`Access`] views when issuing
    //! [`Effect::Vfs`](super::effect::Effect::Vfs). It forks tool-call views
    //! when issuing [`Effect::ToolCall`](super::effect::Effect::ToolCall) and
    //! reuses them for [`Run::request_file`](super::Run::request_file).
    //! Perform each operation through its supplied view alone without widening
    //! or retaining its scope.
    //!
    //! Pick [`effect`](super::effect) for [`VfsAsker`](super::effect::VfsAsker)
    //! and [`VfsReceipt`](super::effect::VfsReceipt) (which settle which answer
    //! variant [`Run::resume`](super::Run::resume) expects), or `runvil-vfs`
    //! directly when building Engine internals or tests that need `Store`.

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
    //! Synchronous, tree-structured cancellation flags that can also be
    //! awaited.
    //!
    //! Reach for this module when canceling a run or a tree of runs from any
    //! thread: pass a [`CancelHandle`] to
    //! [`RunParams::with_cancel`](super::RunParams::with_cancel), keep a clone
    //! to call `cancel`, or await [`Canceled`] in async code. The Engine polls
    //! the flag automatically between chain steps and from the Lua instruction
    //! hook; canceling tears down every chain and withdraws every outstanding
    //! effect, including tool calls marked `survives_stop: true`. The caller
    //! bridges any external async cancellation token into `cancel` and still
    //! answers every withdrawn effect before [`Step::Done`](super::Step::Done).
    //!
    //! Pick something else for finer stops: use `tasks.cancel` in Lua to stop
    //! one task inside a run, or answer a non-withdrawn awaited effect with
    //! [`EffectAnswer::Dropped`](super::effect::EffectAnswer::Dropped) to abort
    //! that single effect while leaving the handle clear.

    pub use runvil_engine_types::cancel::CancelHandle;
    pub use runvil_engine_types::cancel::Canceled;
}

pub mod metrics {
    //! Record type for the unexecuted tool calls a model requested in a round.
    //!
    //! Reach for this module when reading or building [`ToolCallEvent`] inside
    //! `Event::AssistantToolCalls` to correlate provider call ids, model
    //! aliases, raw JSON arguments, and resolved tool/vendor metadata with
    //! later `Event::ToolResult` reports. Engine execution never branches on
    //! these records; treat model-supplied names and arguments as untrusted
    //! data.
    //!
    //! Pick `runvil_types::InferenceMetrics` for token counts and round
    //! timings, [`event`](super::event) for the enclosing
    //! [`Event`](super::event::Event) enum, or [`effect`](super::effect) for
    //! actionable tool calls the caller must actually execute.

    pub use runvil_engine_types::metrics::ToolCallEvent;
}

pub mod markdown {
    //! Heading-shifting Markdown helper for embedding Markdown under an outer
    //! heading.
    //!
    //! Reach for [`write_shifted`] when embedding Markdown text inside a
    //! larger document so its headings shift down (clamped at level 6). A shift
    //! of 0 copies the input verbatim; a nonzero shift normalizes line endings,
    //! strips a single leading UTF-8 byte order mark, skips frontmatter
    //! detection, drops blank-only input, and rewrites headings as ATX
    //! headings.
    //!
    //! Pick [`Prompt`](super::Prompt) when parsing Runvil prompt files with
    //! frontmatter and Lua fences.

    pub use runvil_markdown::write_shifted;
}
