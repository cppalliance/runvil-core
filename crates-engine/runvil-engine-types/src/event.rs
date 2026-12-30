//! Report-only value vocabulary for everything a Runvil Engine run emits.
//!
//! This module solves one problem: giving the Engine and its callers a single
//! serializable enum ([`Event`]) covering lifecycle boundaries, task state
//! changes, model/tool/inbox content, and opt-in debug captures, each stamped
//! with uniform `section` and [`Provenance`] coordinates. Reach for it when
//! consuming events returned by `Run::step` or `Run::deliver`, deserializing
//! recorded JSON event streams, indexing events by `provenance` without
//! inspecting payloads, or passing payload-free boundary constructors (see
//! [`Lifecycle`] and [`event_lifecycle`](crate::event_lifecycle)) to
//! [`Emitter::report`](crate::emitter::Emitter::report).
//!
//! Reach for another module when you need to:
//! - Emit, buffer, or assign sequence numbers to events inside the Engine:
//!   use [`emitter`](crate::emitter) ([`Emitter`](crate::emitter::Emitter)
//!   and [`EventSink`](crate::emitter::EventSink)).
//! - Parse, format, or order task ids and provenance keys: use
//!   [`ids`](crate::ids).
//! - Build or inspect requested tool-call records: use
//!   [`metrics`](crate::metrics) ([`ToolCallEvent`]).
//! - Branch execution or inspect errors: use the run's return values and
//!   [`Error`](runvil_types::Error).
//!
//! # Automatic behavior vs. caller duties
//! The Engine automatically emits events through
//! [`Emitter`](crate::emitter::Emitter) and stamps each event with the task's
//! next sequence number (shared with effects issued by that task). The caller
//! drains batches from `Run::step` and receives `(prior_events, inbox_event)`
//! from `Run::deliver`; on `Run::deliver`, record `prior_events` before
//! `inbox_event` when `inbox_event` is `Some`. Nothing is read back into the
//! Engine through this path: recording every event or dropping them all leaves
//! outputs, errors, and ordering unchanged.
//!
//! If a task exhausts its `u32::MAX` stamp allowance, the shared
//! [`EventSink`](crate::emitter::EventSink) stops issuing stamps and closes
//! with one `RunFailed` event (see [`emitter`](crate::emitter)). Events never
//! retry or alter execution.
//!
//! # Sensitivity
//! Treat all event data as untrusted before persisting, forwarding, or
//! displaying it. Lifecycle variants carry prompt-author-controlled
//! coordinates (`section` and, for library loads, `library`), and
//! [`Event::ModelMetadataDegraded`] may quote backend-supplied values in
//! `message`. Task variants carry author spawn seeds; content variants hold
//! model-, tool-, or user-authored text; debug variants hold unredacted
//! request and response bodies.
//!
//! # Serialized form
//! Each event serializes to one single-line JSON object tagged by `kind` (the
//! variant name in `snake_case`), with only `section`, `provenance`, and any
//! payload fields beside it.

use runvil_types::{InferenceMetrics, InferenceRoundId, InferenceRoundOrigin, ToolId};
use serde::{Deserialize, Serialize};

use crate::ids::{AbandonReason, Provenance, TaskId};
use crate::metrics::ToolCallEvent;

#[cfg(test)]
#[path = "event-tests.rs"]
mod tests;

/// A missing seed defaults to `None`. A present seed can be any JSON value,
/// including null, so read the value before wrapping it in `Some`.
fn present_item<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// Declares the event enum with the two coordinates stamped on every
/// variant ahead of its own fields, and the coordinate accessors over all
/// of them. The macro exists so the coordinates are written once and can
/// never be left off a variant.
macro_rules! events {
    (
        $(#[$enum_meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident {
                    $(
                        $(#[$field_meta:meta])*
                        $field:ident : $ty:ty
                    ),* $(,)?
                }
            ),* $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        #[non_exhaustive]
        pub enum $name {
            $(
                $(#[$variant_meta])*
                $variant {
                    /// Reporting scope for this event: the section's heading
                    /// text, an empty string for the preamble, or the prompt's
                    /// name for a run boundary. Prompt-author-controlled.
                    section: String,
                    /// Deterministic replay key naming the nearest enclosing
                    /// task and this event's sequence position within it
                    /// (shared with effects issued by that task).
                    provenance: Provenance,
                    $(
                        $(#[$field_meta])*
                        $field: $ty,
                    )*
                },
            )*
        }

        impl $name {
            /// Returns the reporting scope without matching every variant.
            ///
            /// Yields the section's heading text, an empty string for the
            /// preamble, or the prompt's name for a run boundary. Prefer this
            /// over pattern matching when you only need the scope name.
            #[must_use]
            pub fn section(&self) -> &str {
                match self {
                    $( $name::$variant { section, .. } )|* => section,
                }
            }

            /// Returns the deterministic replay key without matching every
            /// variant.
            ///
            /// Use this instead of pattern matching when indexing, sorting, or
            /// correlating events and effects within a task.
            #[must_use]
            pub fn provenance(&self) -> &Provenance {
                match self {
                    $( $name::$variant { provenance, .. } )|* => provenance,
                }
            }
        }
    };
}

events! {
    /// One reported occurrence from a Runvil Engine run, carrying its
    /// reporting `section` and deterministic `provenance` replay key.
    ///
    /// Match on an `Event` to record traces, render logs, or correlate model
    /// turns, tool calls, and tasks by `provenance`. Events are strictly
    /// report-only: the Engine never reads them back, so keeping or dropping
    /// them leaves outputs, errors, and ordering unchanged.
    ///
    /// Variants fall into four groups:
    ///
    /// - Lifecycle variants, from [`RunStarted`](Self::RunStarted) through
    ///   [`Lua`](Self::Lua), mark operational boundaries. Most carry only the
    ///   two coordinates and have matching [`Lifecycle`] constants in this
    ///   module. The `Vfs*` variants report the run's `store.*` operations,
    ///   which are performed by the caller.
    /// - Task variants report when a spawned task chain starts or ends.
    /// - Content variants hold model, tool, or inbox content (and inbox wait
    ///   parks via [`InboxWaiting`](Self::InboxWaiting), which has no
    ///   [`Lifecycle`] constant).
    /// - Debug variants capture opt-in, unredacted model request and response
    ///   bodies.
    ///
    /// Every variant serializes to one single-line JSON object tagged by
    /// `kind` (the variant name in `snake_case`), with `section`,
    /// `provenance`, and its payload fields beside it. Use
    /// [`section`](Self::section) and [`provenance`](Self::provenance) to read
    /// the coordinates without matching every variant. Treat all payloads as
    /// untrusted before persisting or forwarding them.
    pub enum Event {
        // Lifecycle: the run and its sections.
        /// Reports that a run passed its startup checks and began executing.
        ///
        /// Emitted under the prompt's name. See [`RUN_STARTED`] for the
        /// [`Lifecycle`] constructor.
        RunStarted {},
        /// Reports that a run completed and returned a value.
        ///
        /// Emitted under the prompt's name. See [`RUN_SUCCEEDED`] for the
        /// [`Lifecycle`] constructor.
        RunSucceeded {},
        /// Reports that a run ended with an error, including when a task
        /// exhausts its `u32::MAX` provenance stamp allowance.
        ///
        /// Inspect the run's returned [`Error`](runvil_types::Error) for the
        /// failure cause and whether retrying is safe; this event carries only
        /// coordinates. See [`RUN_FAILED`] for the [`Lifecycle`] constructor.
        RunFailed {},
        /// Reports that execution entered a section.
        ///
        /// `section` holds the heading text (or is empty for the preamble).
        /// See [`SECTION_STARTED`] for the [`Lifecycle`] constructor.
        SectionStarted {},
        /// Reports that a section entry completed without error.
        ///
        /// See [`SECTION_FINISHED`] for the [`Lifecycle`] constructor.
        SectionFinished {},
        // Lifecycle: model turns and tool calls.
        /// Reports that a model round trip completed and produced a response.
        ///
        /// With debug capture enabled, the turn's [`Request`](Self::Request)
        /// and [`Response`](Self::Response) precede this event: raw payloads
        /// on success, or the synthesized error debug pair when the reply is
        /// [`ErrorCode::EmptyReply`](runvil_types::ErrorCode::EmptyReply).
        /// Any [`ModelMetadataDegraded`](Self::ModelMetadataDegraded) reports
        /// follow it. See [`MODEL_TURN_COMPLETED`] for the [`Lifecycle`]
        /// constructor.
        ModelTurnCompleted {},
        /// Reports that a model round trip returned an error.
        ///
        /// Inspect the run's error or debug [`Response`](Self::Response)
        /// (when enabled) for the error code and message. See
        /// [`MODEL_TURN_FAILED`] for the [`Lifecycle`] constructor.
        ModelTurnFailed {},
        /// Reports that a model turn's reply stopped at the model's length
        /// limit (`length`).
        ///
        /// Emitted before the reply when an
        /// [`AssistantReply`](Self::AssistantReply) is emitted (omitted when a
        /// truncated turn only requests tool calls with empty text and no
        /// metrics). See [`MODEL_TURN_TRUNCATED`] for the [`Lifecycle`]
        /// constructor.
        ModelTurnTruncated {},
        /// Reports that one metadata section of a completed model turn's
        /// response was malformed and degraded to `None`, or that the response
        /// omitted the model name.
        ///
        /// The model turn itself succeeded; do not treat this as a turn
        /// failure or retry on it. The Engine emits one event per degraded
        /// section immediately after [`ModelTurnCompleted`](Self::ModelTurnCompleted).
        ModelMetadataDegraded {
            /// 1-based model-turn counter shared across the run (saturates at
            /// `u32::MAX`) identifying the turn whose response degraded.
            turn: u32,
            /// Engine diagnostic naming the affected metadata section and why
            /// it failed to parse. May quote backend-supplied values; treat it
            /// as untrusted.
            message: String,
        },
        /// Reports that a dispatched tool call completed without error.
        ///
        /// Paired with [`ToolResult`](Self::ToolResult) for the tool's output.
        /// See [`TOOL_CALL_SUCCEEDED`] for the [`Lifecycle`] constructor.
        ToolCallSucceeded {},
        /// Reports that a dispatched tool call returned an error.
        ///
        /// This event carries only coordinates; inspect the paired
        /// [`ToolResult`](Self::ToolResult) when emitted, or the run or tool
        /// error channel otherwise. See [`TOOL_CALL_FAILED`] for the
        /// [`Lifecycle`] constructor.
        ToolCallFailed {},
        // Lifecycle: the section VM.
        /// Reports that a section VM began loading a library section into the
        /// reporting section's environment.
        LuaLibraryLoadStarted {
            /// Path of the library section from the top of the prompt, such as
            /// `/shared_stuff`. Prompt-author-controlled; treat as untrusted.
            library: String,
        },
        /// Reports that a section VM loaded a library section and ran its
        /// blocks without error.
        LuaLibraryLoadSucceeded {
            /// Path of the library section from the top of the prompt, such as
            /// `/shared_stuff`. Prompt-author-controlled; treat as untrusted.
            library: String,
        },
        /// Reports that a section VM failed to load a library section or hit
        /// an error while running its blocks.
        LuaLibraryLoadFailed {
            /// Path of the library section from the top of the prompt, such as
            /// `/shared_stuff`. Prompt-author-controlled; treat as untrusted.
            library: String,
        },
        /// Reports that a section VM began executing a Lua chunk.
        ///
        /// See [`LUA_CHUNK_STARTED`] for the [`Lifecycle`] constructor.
        LuaChunkStarted {},
        /// Reports that a section VM executed a Lua chunk without error.
        ///
        /// See [`LUA_CHUNK_SUCCEEDED`] for the [`Lifecycle`] constructor.
        LuaChunkSucceeded {},
        /// Reports that a section VM failed while executing a Lua chunk.
        ///
        /// See [`LUA_CHUNK_FAILED`] for the [`Lifecycle`] constructor.
        LuaChunkFailed {},
        /// Reports that a section VM began tearing down its state.
        ///
        /// See [`LUA_TEARDOWN_STARTED`] for the [`Lifecycle`] constructor.
        LuaTeardownStarted {},
        /// Reports that a section VM finished tearing down its state.
        ///
        /// See [`LUA_TEARDOWN_SUCCEEDED`] for the [`Lifecycle`] constructor.
        LuaTeardownSucceeded {},
        // Lifecycle: validation.
        /// Reports that semantic validation of a model-visible tool scope
        /// began.
        ///
        /// See [`TOOL_SCOPE_VALIDATION_STARTED`] for the [`Lifecycle`]
        /// constructor.
        ToolScopeValidationStarted {},
        /// Reports that a model-visible tool scope passed semantic validation.
        ///
        /// See [`TOOL_SCOPE_VALIDATION_SUCCEEDED`] for the [`Lifecycle`]
        /// constructor.
        ToolScopeValidationSucceeded {},
        /// Reports that a model-visible tool scope failed semantic validation.
        ///
        /// See [`TOOL_SCOPE_VALIDATION_FAILED`] for the [`Lifecycle`]
        /// constructor.
        ToolScopeValidationFailed {},
        // Lifecycle: operations on a store view of the run (the `store.*` calls).
        /// Reports that a caller-performed `store.write` call succeeded.
        ///
        /// See [`VFS_WRITE_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsWriteSucceeded {},
        /// Reports that a caller-performed `store.write` call failed.
        ///
        /// See [`VFS_WRITE_FAILED`] for the [`Lifecycle`] constructor.
        VfsWriteFailed {},
        /// Reports that a caller-performed `store.append` call succeeded.
        ///
        /// See [`VFS_APPEND_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsAppendSucceeded {},
        /// Reports that a caller-performed `store.append` call failed.
        ///
        /// See [`VFS_APPEND_FAILED`] for the [`Lifecycle`] constructor.
        VfsAppendFailed {},
        /// Reports that a caller-performed `store.read` call (which reads
        /// verbatim) succeeded.
        ///
        /// See [`VFS_READ_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsReadSucceeded {},
        /// Reports that a caller-performed `store.read` call (which reads
        /// verbatim) failed.
        ///
        /// See [`VFS_READ_FAILED`] for the [`Lifecycle`] constructor.
        VfsReadFailed {},
        /// Reports that a caller-performed `store.read_numbered` call
        /// succeeded.
        ///
        /// See [`VFS_READ_NUMBERED_SUCCEEDED`] for the [`Lifecycle`]
        /// constructor.
        VfsReadNumberedSucceeded {},
        /// Reports that a caller-performed `store.read_numbered` call failed.
        ///
        /// See [`VFS_READ_NUMBERED_FAILED`] for the [`Lifecycle`] constructor.
        VfsReadNumberedFailed {},
        /// Reports that a caller-performed `store.str_replace` call succeeded.
        ///
        /// See [`VFS_REPLACE_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsReplaceSucceeded {},
        /// Reports that a caller-performed `store.str_replace` call failed.
        ///
        /// See [`VFS_REPLACE_FAILED`] for the [`Lifecycle`] constructor.
        VfsReplaceFailed {},
        /// Reports that a caller-performed `store.delete` call succeeded.
        ///
        /// See [`VFS_DELETE_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsDeleteSucceeded {},
        /// Reports that a caller-performed `store.delete` call failed.
        ///
        /// See [`VFS_DELETE_FAILED`] for the [`Lifecycle`] constructor.
        VfsDeleteFailed {},
        /// Reports that a caller-performed `store.glob` call succeeded.
        ///
        /// See [`VFS_GLOB_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsGlobSucceeded {},
        /// Reports that a caller-performed `store.glob` call failed.
        ///
        /// See [`VFS_GLOB_FAILED`] for the [`Lifecycle`] constructor.
        VfsGlobFailed {},
        /// Reports that a caller-performed `store.exists` check succeeded.
        ///
        /// See [`VFS_EXISTS_SUCCEEDED`] for the [`Lifecycle`] constructor.
        VfsExistsSucceeded {},
        /// Reports that a caller-performed `store.exists` check failed.
        ///
        /// See [`VFS_EXISTS_FAILED`] for the [`Lifecycle`] constructor.
        VfsExistsFailed {},
        // Lifecycle: the author's checkpoints.
        /// Reports a validated Lua `log(message)` checkpoint emitted by the
        /// prompt.
        ///
        /// This is the one prompt-author checkpoint in the event stream.
        /// Prompt authors must never put arguments, model replies, tool data,
        /// credentials, paths, or store contents in `message`; callers must
        /// still treat it as untrusted when persisting or displaying it.
        Lua {
            /// Author-supplied checkpoint text, verbatim. Treat as untrusted.
            message: String,
        },
        // Tasks.
        /// Reports that a task chain was started by `tasks.spawn` or by one
        /// arm of the `fanout` shim.
        ///
        /// Emitted under the spawning section. Its payload carries the spawn
        /// seeds needed to start the same chain again under the same
        /// [`TaskId`]. Treat the seed values as untrusted when persisting or
        /// displaying events.
        TaskStarted {
            /// Hierarchical id of the newly started task chain.
            task: TaskId,
            /// Name of the section where the task chain begins executing.
            target: String,
            /// Chain-specific `args` provided by `opts.args` (a string argument
            /// is wrapped under `text`), or `None` when the chain reads its
            /// spawner's `args`.
            args: Option<serde_json::Value>,
            /// Optional `opts.item` seed installed as the chain's `item`
            /// global.
            ///
            /// An absent seed omits the JSON key and deserializes as `None`.
            /// An explicit JSON `null` is preserved on the wire as
            /// `"item": null` and deserializes as `Some(Value::Null)`.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "present_item"
            )]
            item: Option<serde_json::Value>,
            /// Optional `opts.index` seed exposed inside the chain as
            /// `sys.index`.
            index: Option<u64>,
            /// Snapshot of the spawner's `var` state that the new chain seeds
            /// from.
            var: serde_json::Value,
        },
        /// Reports that a task finished successfully and ended its lifecycle.
        ///
        /// Emitted under the task's target section either when the task chain
        /// returned a result or when the run closed a task that was idle after
        /// `tasks.reply` to stay within the idle cap (keeping its latest reply
        /// as its result).
        TaskSucceeded {
            /// Hierarchical id of the task that succeeded.
            task: TaskId,
        },
        /// Reports that a task chain ended with an error.
        ///
        /// Emitted under the task's target section. This event carries only
        /// the task id; inspect the run or task wait result for the error.
        TaskFailed {
            /// Hierarchical id of the task that failed.
            task: TaskId,
        },
        /// Reports that a task ended because its owner explicitly canceled it.
        ///
        /// Emitted once per canceled task under its target section. Contrast
        /// with [`TaskAbandoned`](Self::TaskAbandoned), where the task ended
        /// because its owner chain or the run ended while it was still live.
        TaskCanceled {
            /// Hierarchical id of the task that was canceled.
            task: TaskId,
        },
        /// Reports that a live task ended because its owner chain or the run
        /// terminated.
        ///
        /// Contrast with [`TaskCanceled`](Self::TaskCanceled), which marks an
        /// explicit cancellation by the owner. Inspect `reason` to distinguish
        /// owner return, failure, tool-loop exhaustion, abort, or run end.
        TaskAbandoned {
            /// Hierarchical id of the task that was abandoned.
            task: TaskId,
            /// Why the task lost its owner or ended with the run.
            reason: AbandonReason,
        },
        // Content.
        /// Reports one completed block of model thinking (reasoning output).
        ///
        /// Correlate it with the turn's reply or tool calls via `round` and
        /// `turn`.
        Thinking {
            /// 1-based model-turn counter shared across the run (saturates at
            /// `u32::MAX`) for the turn that produced this block.
            turn: u32,
            /// Identifier of the inference round that produced this block,
            /// matching the id on its `Chat` effect.
            round: InferenceRoundId,
            /// Model identifier reported for the turn.
            model: String,
            /// Completed thinking text. Untrusted model output.
            text: String,
        },
        /// Reports one completed assistant text reply from a model round.
        ///
        /// Check `origin` to distinguish a programmatic `infer` round from a
        /// user-facing `chat` turn. If the reply stopped at the length limit,
        /// [`ModelTurnTruncated`](Self::ModelTurnTruncated) precedes it.
        AssistantReply {
            /// 1-based model-turn counter shared across the run (saturates at
            /// `u32::MAX`) for the turn that produced this reply.
            turn: u32,
            /// Identifier of the inference round that produced this reply,
            /// matching the id on its `Chat` effect.
            round: InferenceRoundId,
            /// Assistant reply text. Untrusted model output.
            text: String,
            /// Stop label supplied by the provider, or `None` when omitted.
            finish_reason: Option<String>,
            /// Model identifier reported for the turn.
            model: String,
            /// Token usage and timing measurements reported for the call, when
            /// available.
            metrics: Option<InferenceMetrics>,
            /// Kind of round that produced the reply: programmatic inference
            /// (`infer`) or a user-facing chat turn (`chat`).
            origin: InferenceRoundOrigin,
        },
        /// Reports one batch of tool calls requested by the model, emitted
        /// before dispatch.
        ///
        /// Match dispatched outcomes via [`ToolResult`](Self::ToolResult)
        /// using `turn` together with each call's id (providers reuse ids
        /// across turns).
        AssistantToolCalls {
            /// 1-based model-turn counter shared across the run (saturates at
            /// `u32::MAX`) for the turn that requested these calls.
            turn: u32,
            /// Identifier of the inference round that requested these calls,
            /// matching the id on its `Chat` effect.
            round: InferenceRoundId,
            /// Model identifier reported for the turn.
            model: String,
            /// Requested tool calls with untrusted model-authored names and
            /// arguments.
            calls: Vec<ToolCallEvent>,
        },
        /// Reports the output of one dispatched tool call.
        ToolResult {
            /// Turn counter shared across the run (saturates at `u32::MAX`):
            /// model calls use the 1-based model-turn counter, while script
            /// calls use the current completed-turn count (0 before the first
            /// model turn completes).
            turn: u32,
            /// Provider-issued tool-call id for a model call, or an empty
            /// string for a script call.
            ///
            /// Always scope this id by `turn`, because providers recycle ids
            /// such as `call_1` across rounds.
            tool_call_id: String,
            /// Prompt alias that the call invoked.
            alias: String,
            /// Resolved [`ToolId`] that `alias` mapped to.
            tool: ToolId,
            /// Vendor label for the tool's Pack, omitted on the wire when
            /// `None`.
            ///
            /// The Engine reports `runvil` for its built-in discovery tools
            /// even without a roster. Other tools carry their Pack's roster
            /// vendor, or `None` for ad hoc tools and missing vendors.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            vendor: Option<String>,
            /// Tool output text. Treat as untrusted unless `trusted` is
            /// `true` (and note that guard wrapping for untrusted text is
            /// currently disabled in `runvil-engine-types`, so external text
            /// passes through unchanged).
            content: String,
            /// Whether dispatch treated the output as trusted
            /// ([`ToolOutputTrust::Trusted`](runvil_types::ToolOutputTrust::Trusted)),
            /// rather than untrusted output.
            trusted: bool,
        },
        /// Reports that a message entered a chain's inbox via `Run::deliver`
        /// or `tasks.send`, stamped under the receiving chain's provenance.
        ///
        /// `Run::deliver` returns it as the second tuple element when the run
        /// accepts the message (or `None` when the run is `Done`, ending
        /// without stamp room, or at the stamp limit). A `tasks.send` message
        /// emits it in the step that applies the send, or, if the target task
        /// is still awaiting admission, right after that task's
        /// [`TaskStarted`](Self::TaskStarted).
        InboxMessage {
            /// Message text as delivered. Untrusted input from the sender.
            text: String,
        },
        /// Reports that a chain parked in `tasks.receive()` or `tasks.reply`
        /// because its inbox was empty.
        ///
        /// Emitted under the waiting chain's provenance in the step where it
        /// parks. Serializes with `kind` set to `inbox_waiting`. This variant
        /// has no [`Lifecycle`] constant.
        InboxWaiting {},
        // Debug.
        /// Captures the opt-in debug request for one model turn.
        ///
        /// Emitted only when debug capture is enabled on the run's
        /// [`Emitter`](crate::emitter::Emitter). Treat `body` as unredacted:
        /// even a synthesized failure summary can include the full prompt.
        Request {
            /// 1-based model-turn counter shared across the run (saturates at
            /// `u32::MAX`).
            turn: u32,
            /// Raw request payload on success (or JSON `null` if the reply
            /// lacked a raw exchange). On failure (or
            /// [`EmptyReply`](runvil_types::ErrorCode::EmptyReply)), a summary
            /// of `model`, `messages`, and any `tools` (or JSON `null` if
            /// unavailable).
            body: serde_json::Value,
        },
        /// Captures the opt-in debug response for one model turn alongside
        /// parsed metadata.
        ///
        /// Emitted only when debug capture is enabled on the run's
        /// [`Emitter`](crate::emitter::Emitter). Treat `body` and metadata as
        /// unredacted backend output.
        Response {
            /// 1-based model-turn counter shared across the run (saturates at
            /// `u32::MAX`).
            turn: u32,
            /// Raw response payload on success (or JSON `null` if the reply
            /// lacked a raw exchange). On failure (or
            /// [`EmptyReply`](runvil_types::ErrorCode::EmptyReply)), a
            /// synthesized `error` object with `code` and `message`.
            body: serde_json::Value,
            /// Stop reason label from the completed response (or from the
            /// error's finish-reason fact on failure), when available.
            finish_reason: Option<String>,
            /// Message `reasoning_content` supplied by the backend, when
            /// present.
            reasoning_content: Option<String>,
        },
    }
}

/// Function pointer that constructs one payload-free lifecycle [`Event`]
/// variant from a `section` name and [`Provenance`] replay key.
///
/// Use the uppercase constants in this module (such as [`RUN_STARTED`]) when
/// calling [`Emitter::report`](crate::emitter::Emitter::report) or storing a
/// table of boundary constructors instead of spelling out struct variants.
pub type Lifecycle = fn(String, Provenance) -> Event;

/// Declares one constant per payload-free lifecycle variant, each the
/// variant's constructor over the two coordinates.
macro_rules! lifecycle_constants {
    ($($name:ident => $variant:ident),* $(,)?) => {
        $(
            #[doc = concat!(
                "Constructs [`Event::", stringify!($variant), "`] from a `section` name and [`Provenance`] replay key.\n\n",
                "Pass this to [`Emitter::report`](crate::emitter::Emitter::report) to emit the payload-free boundary without spelling out the struct variant."
            )]
            pub const $name: Lifecycle = |section, provenance| Event::$variant {
                section,
                provenance,
            };
        )*

        /// Every payload-free lifecycle constructor beside its variant
        /// name, for a test that pins the list to the enum.
        #[cfg(test)]
        pub(crate) const ALL: &[(&str, Lifecycle)] = &[
            $((stringify!($variant), $name),)*
        ];
    };
}

lifecycle_constants! {
    RUN_STARTED => RunStarted,
    RUN_SUCCEEDED => RunSucceeded,
    RUN_FAILED => RunFailed,
    SECTION_STARTED => SectionStarted,
    SECTION_FINISHED => SectionFinished,
    MODEL_TURN_COMPLETED => ModelTurnCompleted,
    MODEL_TURN_FAILED => ModelTurnFailed,
    MODEL_TURN_TRUNCATED => ModelTurnTruncated,
    TOOL_CALL_SUCCEEDED => ToolCallSucceeded,
    TOOL_CALL_FAILED => ToolCallFailed,
    LUA_CHUNK_STARTED => LuaChunkStarted,
    LUA_CHUNK_SUCCEEDED => LuaChunkSucceeded,
    LUA_CHUNK_FAILED => LuaChunkFailed,
    LUA_TEARDOWN_STARTED => LuaTeardownStarted,
    LUA_TEARDOWN_SUCCEEDED => LuaTeardownSucceeded,
    TOOL_SCOPE_VALIDATION_STARTED => ToolScopeValidationStarted,
    TOOL_SCOPE_VALIDATION_SUCCEEDED => ToolScopeValidationSucceeded,
    TOOL_SCOPE_VALIDATION_FAILED => ToolScopeValidationFailed,
    VFS_WRITE_SUCCEEDED => VfsWriteSucceeded,
    VFS_WRITE_FAILED => VfsWriteFailed,
    VFS_APPEND_SUCCEEDED => VfsAppendSucceeded,
    VFS_APPEND_FAILED => VfsAppendFailed,
    VFS_READ_SUCCEEDED => VfsReadSucceeded,
    VFS_READ_FAILED => VfsReadFailed,
    VFS_READ_NUMBERED_SUCCEEDED => VfsReadNumberedSucceeded,
    VFS_READ_NUMBERED_FAILED => VfsReadNumberedFailed,
    VFS_REPLACE_SUCCEEDED => VfsReplaceSucceeded,
    VFS_REPLACE_FAILED => VfsReplaceFailed,
    VFS_DELETE_SUCCEEDED => VfsDeleteSucceeded,
    VFS_DELETE_FAILED => VfsDeleteFailed,
    VFS_GLOB_SUCCEEDED => VfsGlobSucceeded,
    VFS_GLOB_FAILED => VfsGlobFailed,
    VFS_EXISTS_SUCCEEDED => VfsExistsSucceeded,
    VFS_EXISTS_FAILED => VfsExistsFailed,
}
