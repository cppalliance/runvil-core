//! Shared run-support types for deterministic Runvil Engine runs.
//!
//! Use this crate when you are working inside an Engine crate (or integrating
//! closely with one) and need run coordination primitives without pulling in
//! the Lua VM, prompt parser, or runtime loop: cancellation flags, event
//! reporting, hierarchical task IDs, run seeds, tool catalogs, Pack
//! declarations, global name validation, and model-decision checks.
//!
//! Pick a different crate when your task is higher or lower level:
//!
//! - Import general shared values such as [`Error`](runvil_types::Error),
//!   [`Timestamp`](runvil_types::Timestamp), [`ModelId`](runvil_types::ModelId),
//!   [`ToolId`](runvil_types::ToolId),
//!   [`ToolDescriptor`](runvil_types::ToolDescriptor), and
//!   [`InferenceMetrics`](runvil_types::InferenceMetrics) directly from
//!   `runvil_types`.
//! - Use `runvil-engine` to parse prompt files and execute runs.
//! - Outside work - tool execution and external requests - belongs to the
//!   Harness, which answers effects by [`ToolId`](runvil_types::ToolId).
//!
//! Events only report what happened. Recording every event or dropping all of
//! them leaves a run's outputs, errors, and ordering unchanged. Guard wrapping
//! in [`untrusted`] is currently disabled and returns external text unchanged,
//! so callers must still treat external text as untrusted data.
//!
//! ## Invariants
//!
//! - In-workspace crate dependencies are currently limited to `runvil-types`
//!   and `runvil-prelude` (plus external crates `indexmap`, `serde`,
//!   `serde_json`, and `sha2`). `cargo test -p build-xtask` enforces the
//!   product and container boundaries for Engine crates (allowing only
//!   `crates-engine/*`, `runvil-types`, `runvil-vfs`, `runvil-prelude`,
//!   `runvil-context`, and `runvil-tools`).
//! - Events report outcomes only; Engine execution never branches on them.
//! - Guard wrapping is disabled. Keep assistant replay and tool-call wire
//!   payloads outside it. Extend delimiter tables with a family rationale
//!   rather than broadening matchers. Fullwidth names are the open class.
//! - [`place`](runvil_types::place) is the only code that gives a location its
//!   prompt file or turns a known line into a prompt location, and
//!   [`coordinates`](runvil_types::coordinates) is the only code that formats a
//!   location as `file:line`. The parser's span constructors build file-less
//!   spans that `place` completes, and the Lua crate's
//!   `make_internal_at_error` writes Rust locations.
//! - A located failure's
//!   [`located_message`](runvil_types::Error::located_message) ends with
//!   ` (at file:line)`, except that a structure or fence failure ends with
//!   ` (prompt ..., file, line ..., column ...)` (omitting `prompt ...` or the
//!   file when absent) and a frontmatter failure ends with
//!   ` (file, line ..., column ...)` (omitting the file when absent).

pub mod cancel;
pub mod emitter;
pub mod event;

/// Alias of [`event`] used for its payload-free lifecycle boundary constants.
///
/// Reach for this re-export at Engine emit sites that pass a [`Lifecycle`](event::Lifecycle)
/// constructor (such as `RUN_STARTED` or `SECTION_FINISHED`) to
/// [`Emitter::report`](emitter::Emitter::report). Pick [`event`] when working
/// with the [`Event`](event::Event) enum directly.
pub use crate::event as event_lifecycle;

pub mod ids;
pub mod metrics;
pub mod model_checks;
pub mod names;
pub mod packs;
pub mod seed;

#[cfg(test)]
mod test_support;
mod text;

pub mod tools;
pub mod untrusted;
