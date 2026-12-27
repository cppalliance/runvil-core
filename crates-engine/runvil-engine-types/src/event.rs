//! The Engine's event vocabulary: everything a run reports, as values.
//!
//! An [`Event`] is one thing that happened during a run, returned to the
//! caller from `Run::step` beside the effects the run wants performed, and
//! from `Run::deliver` beside the events a delivered message caused. It is
//! the one report-only vocabulary: lifecycle boundaries, content the model,
//! tools, and user produced, and the opt-in debug capture, in one
//! serializable enum. The Engine emits through an
//! [`Emitter`](crate::emitter::Emitter), the caller receives it from `step`
//! and from `deliver`, and nothing is ever read back into the Engine by this
//! path: recording every
//! event or dropping them all leaves a run's outputs, errors, and ordering
//! unchanged. The payload-free lifecycle variants have named constructors
//! in [`event_lifecycle`](crate::event_lifecycle) for the Engine's emit
//! sites.
//!
//! Every variant includes two coordinates before its payload: `section`
//! (the reporting section's heading, empty for the preamble, or the
//! prompt's name for a run boundary) and `provenance` (the
//! [`Provenance`] replay key: the nearest enclosing task and the item's
//! position within it). A caller can key every event by `provenance`
//! alone, without inspecting the payload.
//!
//! # Sensitivity
//! Lifecycle variants have no payload beyond their coordinates and, for
//! the library loads, the library's path, all author-controlled
//! (`section` is a heading's text or the prompt's name, and `library` a
//! path made of headings);
//! the exception is
//! `ModelMetadataDegraded`, whose message may quote values from a
//! backend's response. Content variants hold model-, tool-, or
//! user-authored text; task variants hold the author's spawn seeds; debug
//! variants hold the verbatim request and response bodies. A caller that
//! persists or forwards events must treat all of it as untrusted.
//!
//! # Serialized form
//! One event serializes to one JSON object tagged by `kind` (the variant
//! name in `snake_case`) with the two coordinates and then the payload
//! fields beside it.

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
                    /// The reporting scope: a section's heading text,
                    /// which is empty for the preamble, or the prompt's
                    /// name for a run boundary.
                    section: String,
                    /// The replay key: the nearest enclosing task and this
                    /// event's position within it.
                    provenance: Provenance,
                    $(
                        $(#[$field_meta])*
                        $field: $ty,
                    )*
                },
            )*
        }

        impl $name {
            /// The reporting scope this event was reported under.
            #[must_use]
            pub fn section(&self) -> &str {
                match self {
                    $( $name::$variant { section, .. } )|* => section,
                }
            }

            /// The replay key: the nearest enclosing task and this event's
            /// position within it.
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
    /// One thing that happened during a run.
    ///
    /// Variants fall into four groups:
    ///
    /// - Lifecycle variants, from the first through [`Lua`](Self::Lua),
    ///   mark operational boundaries. The payload-free ones carry only
    ///   the coordinates. The `Vfs` variants report the run's
    ///   `store.*` calls, which go through the caller.
    /// - Task variants report a task chain's start and end.
    /// - Content variants hold what a model, a tool, or a user produced.
    /// - Debug variants report the model exchange or a diagnostic fallback.
    ///
    /// Every variant has two coordinates ahead of its payload: `section`
    /// and `provenance`. An event serializes to one
    /// JSON object tagged by `kind`, the variant name in `snake_case`, with
    /// the coordinates and the payload fields beside it.
    pub enum Event {
        // Lifecycle: the run and its sections.
        /// A run passed its start checks and began.
        RunStarted {},
        /// A run returned a value.
        RunSucceeded {},
        /// A run returned an error.
        RunFailed {},
        /// A section entry began.
        SectionStarted {},
        /// A section entry completed successfully.
        SectionFinished {},
        // Lifecycle: model turns and tool calls.
        /// A model round trip completed successfully.
        ModelTurnCompleted {},
        /// A model round trip returned an error.
        ModelTurnFailed {},
        /// A model turn returned a text reply that stopped at the model's
        /// length limit.
        ModelTurnTruncated {},
        /// One metadata section of a completed model turn's response was
        /// present but malformed and degraded to `None`, or the response
        /// omitted the model name. The turn itself succeeded; each degraded
        /// section reports once, after the turn's `model_turn_completed`.
        ModelMetadataDegraded {
            /// The model-turn counter the response was served under.
            turn: u32,
            /// The Engine's sentence naming the section and why it failed
            /// to parse; it may quote backend-supplied values.
            message: String,
        },
        /// A tool dispatch completed successfully.
        ToolCallSucceeded {},
        /// A tool dispatch returned an error.
        ToolCallFailed {},
        // Lifecycle: the section VM.
        /// A section VM began loading a library section into the reporting
        /// section's environment.
        LuaLibraryLoadStarted {
            /// The library section's path from the top of the prompt,
            /// such as `/shared_stuff`.
            library: String,
        },
        /// A section VM loaded a library section and ran its blocks
        /// successfully.
        LuaLibraryLoadSucceeded {
            /// The library section's path from the top of the prompt.
            library: String,
        },
        /// A section VM failed to load a library section or run its blocks.
        LuaLibraryLoadFailed {
            /// The library section's path from the top of the prompt.
            library: String,
        },
        /// A section VM began executing a Lua chunk.
        LuaChunkStarted {},
        /// A section VM executed a Lua chunk successfully.
        LuaChunkSucceeded {},
        /// A section VM failed to execute a Lua chunk.
        LuaChunkFailed {},
        /// A section VM began teardown.
        LuaTeardownStarted {},
        /// A section VM completed teardown.
        LuaTeardownSucceeded {},
        // Lifecycle: validation.
        /// Semantic validation of a model-visible tool scope began.
        ToolScopeValidationStarted {},
        /// A model-visible tool scope passed semantic validation.
        ToolScopeValidationSucceeded {},
        /// A model-visible tool scope failed semantic validation.
        ToolScopeValidationFailed {},
        // Lifecycle: operations on a store view of the run (the `store.*` calls).
        /// A `store.write` call succeeded.
        VfsWriteSucceeded {},
        /// A `store.write` call failed.
        VfsWriteFailed {},
        /// A `store.append` call succeeded.
        VfsAppendSucceeded {},
        /// A `store.append` call failed.
        VfsAppendFailed {},
        /// A `store.read` call, which reads verbatim, succeeded.
        VfsReadSucceeded {},
        /// A `store.read` call, which reads verbatim, failed.
        VfsReadFailed {},
        /// A `store.read_numbered` call succeeded.
        VfsReadNumberedSucceeded {},
        /// A `store.read_numbered` call failed.
        VfsReadNumberedFailed {},
        /// A `store.str_replace` call succeeded.
        VfsReplaceSucceeded {},
        /// A `store.str_replace` call failed.
        VfsReplaceFailed {},
        /// A `store.delete` call succeeded.
        VfsDeleteSucceeded {},
        /// A `store.delete` call failed.
        VfsDeleteFailed {},
        /// A `store.glob` call succeeded.
        VfsGlobSucceeded {},
        /// A `store.glob` call failed.
        VfsGlobFailed {},
        /// A `store.exists` existence check succeeded.
        VfsExistsSucceeded {},
        /// A `store.exists` existence check failed.
        VfsExistsFailed {},
        // Lifecycle: the author's checkpoints.
        /// The one author-controlled checkpoint: a validated Lua
        /// `log(message)`. Prompt authors must never place arguments,
        /// replies, tool data, credentials, paths, or store contents in it.
        Lua {
            /// The author's checkpoint text, verbatim.
            message: String,
        },
        // Tasks.
        /// A task chain was started by `tasks.spawn` or by the `fanout` shim
        /// for each of its arms. The payload is the task's spawn seeds:
        /// everything the caller needs to start the same chain again under
        /// the same id. The event is reported under the spawning section.
        TaskStarted {
            /// The task's id: its chain's hierarchical id.
            task: TaskId,
            /// The name of the section the task's chain starts at.
            target: String,
            /// The chain's own `args`, when `opts.args` gave them: the
            /// object the chain reads, which for a string is that string
            /// under `text`. A chain given none reads its spawner's.
            args: Option<serde_json::Value>,
            /// The `opts.item` seed installed as the chain's `item` global,
            /// when given. An absent seed omits this field. An explicit
            /// JSON null is preserved as `"item": null`.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "present_item"
            )]
            item: Option<serde_json::Value>,
            /// The `opts.index` seed reported as the chain's `sys.index`,
            /// when given.
            index: Option<u64>,
            /// The spawner's `var` snapshot the chain seeds from.
            var: serde_json::Value,
        },
        /// A task's chain ended with a result, which ends the task, or the
        /// run closed a task idle after `tasks.reply` to keep to its idle
        /// cap, keeping the task's latest reply as its result. The event is
        /// reported under the task's target section.
        TaskSucceeded {
            /// The task's id.
            task: TaskId,
        },
        /// A task's chain ended with an error, which ends the task. The
        /// event is reported under the task's target section.
        TaskFailed {
            /// The task's id.
            task: TaskId,
        },
        /// A task ended because its owner canceled it on purpose. The event
        /// is reported once per task, under the task's target section.
        TaskCanceled {
            /// The task's id.
            task: TaskId,
        },
        /// A task ended because it lost its owner: its owner chain ended
        /// while the task was live, and the Engine ended the task.
        TaskAbandoned {
            /// The task's id.
            task: TaskId,
            /// How the owner ended.
            reason: AbandonReason,
        },
        // Content.
        /// One completed block of model thinking.
        Thinking {
            /// The model-turn counter the block was produced under.
            turn: u32,
            /// The round that produced it: the id its `Chat` effect held.
            round: InferenceRoundId,
            /// The model that produced it.
            model: String,
            /// The thinking text: untrusted model output.
            text: String,
        },
        /// One completed assistant reply: a model round's text reply,
        /// carrying the [`InferenceRoundOrigin`] of the round that produced it.
        AssistantReply {
            /// The model-turn counter the reply was produced under.
            turn: u32,
            /// The round that produced it: the id its `Chat` effect held.
            round: InferenceRoundId,
            /// The reply text: untrusted model output.
            text: String,
            /// The provider's stop label, when it sent one.
            finish_reason: Option<String>,
            /// The model that produced the reply.
            model: String,
            /// The call's measurements, when any were reported.
            metrics: Option<InferenceMetrics>,
            /// The kind of round that produced the reply: a programmatic
            /// inference round (`infer`) or a user-facing chat turn
            /// (`chat`).
            origin: InferenceRoundOrigin,
        },
        /// One batch of tool calls the model requested, reported before
        /// dispatch.
        AssistantToolCalls {
            /// The model-turn counter the batch was requested under.
            turn: u32,
            /// The round that requested it: the id its `Chat` effect held.
            round: InferenceRoundId,
            /// The model that requested the calls.
            model: String,
            /// The calls: untrusted model-authored names and arguments.
            calls: Vec<ToolCallEvent>,
        },
        /// The result of one dispatched tool call.
        ToolResult {
            /// The model-turn counter the call was dispatched under.
            turn: u32,
            /// Empty for a script call. For a model call, the provider's
            /// tool-call id. Scope it by turn because providers reuse ids.
            tool_call_id: String,
            /// The alias the call named.
            alias: String,
            /// The tool `alias` resolved to.
            tool: ToolId,
            /// The Engine reports `runvil` for its discovery tools even
            /// without a roster. Other tools use their Pack's roster
            /// vendor, or `None` for an adhoc tool or a missing vendor.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            vendor: Option<String>,
            /// The tool's output: untrusted unless `trusted`.
            content: String,
            /// Whether the dispatch treated the tool as trusted (its output
            /// not nonce-wrapped).
            trusted: bool,
        },
        /// A message entered a chain's inbox, from `Run::deliver` or
        /// `tasks.send`, under the receiving chain's provenance.
        /// `Run::deliver` returns it last; the step that applies a
        /// `tasks.send` message emits it, or, for a task still waiting for
        /// admission, the step that admits the task, right after its
        /// `TaskStarted`.
        InboxMessage {
            /// The message as sent: untrusted text from whoever sent it.
            text: String,
        },
        /// A chain parked in `tasks.receive()` or `tasks.reply`
        /// with its inbox empty. Emitted under its provenance
        /// in the step where it parks. Serialized with kind
        /// `inbox_waiting`.
        InboxWaiting {},
        // Debug.
        /// Debug request for one model turn. Treat it as unredacted:
        /// even a synthesized summary can include the full prompt.
        Request {
            /// The 1-based model-turn number within the run.
            turn: u32,
            /// The attached request on success, or JSON null if the reply
            /// lacks an exchange. On failure, a summary of the model,
            /// messages and any tools, or null if unavailable.
            body: serde_json::Value,
        },
        /// Debug response for one model turn, with parsed metadata.
        Response {
            /// The 1-based model-turn number within the run.
            turn: u32,
            /// The attached response on success, or JSON null if the reply
            /// lacks an exchange. On failure, a synthesized `error` object
            /// with the code and message.
            body: serde_json::Value,
            /// The choice's `finish_reason`, when the backend supplied one.
            finish_reason: Option<String>,
            /// The message's `reasoning_content`, when the backend supplied
            /// one.
            reasoning_content: Option<String>,
        },
    }
}

/// A payload-free lifecycle boundary: the constructor of one [`Event`]
/// variant that takes only the two coordinates.
pub type Lifecycle = fn(String, Provenance) -> Event;

/// Declares one constant per payload-free lifecycle variant, each the
/// variant's constructor over the two coordinates.
macro_rules! lifecycle_constants {
    ($($name:ident => $variant:ident),* $(,)?) => {
        $(
            #[doc = concat!("The [`Event::", stringify!($variant), "`] boundary.")]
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
