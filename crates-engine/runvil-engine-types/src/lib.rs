//! Small shared run-support primitives for the Runvil runtime.
//!
//! [`untrusted`] currently passes external text through unchanged.
//! [`cancel`] is the polled `AtomicBool` cancellation tree the Engine
//! observes. [`event`] is the value form of a run's reports, the
//! [`Event`](event::Event) enum a run returns from `step` and from
//! `deliver`, with the
//! payload-free boundaries' constructors in [`event_lifecycle`];
//! [`emitter`] is the provenance-stamping [`Emitter`](emitter::Emitter)
//! every Engine crate reports through and the [`EventSink`](emitter::EventSink)
//! a run drains. [`metrics`] records the tool calls a model requested.
//! Events report token counts and timings with [`runvil_types::InferenceMetrics`].
//! [`tools`] holds the caller-provided
//! [`ToolCatalog`](tools::ToolCatalog).
//! [`packs`] covers Pack declarations and preludes. The
//! Harness supplies the implementations and the Engine requests tools
//! by their [`ToolId`](runvil_types::ToolId).
//! [`ids`] is the hierarchical, deterministic
//! identity of a run's chains and tasks and the [`Provenance`](ids::Provenance)
//! replay key stamped on every effect and event. [`seed`] holds the
//! caller's [`RunSeed`](seed::RunSeed) and its one-way derivations.
//! Import shared values such as [`Timestamp`](runvil_types::Timestamp)
//! and [`Error`](runvil_types::Error) directly from `runvil_types`.
//!
//! ## Invariants
//!
//! - May depend on: `runvil-types`. `cargo test -p build-xtask`
//!   enforces the product and container boundaries.
//! - Events report outcomes. Engine execution never branches on them.
//! - Guard wrapping is disabled. Keep assistant replay and tool-call wire
//!   payloads outside it. Extend delimiter tables with a family rationale
//!   rather than broadening matchers. Fullwidth names are the open class.
//! - [`place`](runvil_types::place) is the only code that gives a location its
//!   prompt file or turns a known line into a prompt location, and
//!   [`coordinates`](runvil_types::coordinates) is the only code that formats a
//!   location as `file:line`. The parser's span constructors build
//!   file-less spans that `place` completes, and the Lua crate's
//!   `make_internal_at_error` writes Rust locations.
//! - A located failure's
//!   [`located_message`](runvil_types::Error::located_message) ends with
//!   ` (at file:line)`, except that a structure or fence failure, the
//!   parser's own, ends with ` (prompt ..., file, line ..., column ...)`,
//!   and a frontmatter failure with ` (file, line ..., column ...)`.

pub mod cancel;
pub mod emitter;
pub mod event;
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
