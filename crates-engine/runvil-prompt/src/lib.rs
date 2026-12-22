//! Loads a prompt file: its frontmatter, its Markdown structure, and its Lua.
//!
//! A prompt is one markdown file: YAML frontmatter, then a body. When the
//! first Markdown element in the body is a non-empty H1 heading, the parser
//! ignores it as the document title (and refuses any later H1 in that body).
//! Every remaining heading in the body starts a section, and the body's
//! shallowest section heading level is its top level. The preamble, the
//! content before the first section heading (after any ignored leading H1),
//! is the first top-level section when it holds a `lua` fence, and
//! commentary otherwise. A section's content is an alternating sequence of
//! exact `lua` fences and prose ([`Block`]). Sections nest recursively, each
//! heading one level deeper than its parent, through H6. A section with a
//! prologue, prose, and an epilog is exactly `[Lua, Prose, Lua]`.
//!
//! Prose capture follows the pending-Markdown model: Markdown accumulates
//! from the preamble's start (after any ignored leading H1 title) and after
//! each heading or ordinary `lua` fence, and each prose block is the
//! pending buffer the following `lua` fence consumes. A `---` thematic break
//! resets the pending buffer without becoming part of the prose; it has
//! no control-flow meaning, so content below a break parses and runs
//! normally. Markdown left after the final `lua` fence is inert trailing
//! commentary, never an error.
//!
//! Every `lua` fence in the body compiles at load time, so
//! a loaded [`Prompt`] is ready to run: a syntax error surfaces here, never
//! partway through a run.
//!
//! The frontmatter's `args` key declares the one JSON object a caller
//! passes the prompt, as a subset of JSON Schema ([`ArgsSchema`]). For the
//! executor, [`detail::accept_args`] checks the arguments of a run against
//! it, and [`detail::accept_args_value`] the arguments a chain passes when
//! it executes the prompt.
//!
//! The frontmatter's `name`, `title`, `description`, `args`, and
//! `annotations` keys build the prompt's [`ToolInfo`](runvil_engine_types::tools::ToolInfo)
//! for publishing it as a tool ([`Prompt::tool_info`]). The Engine never
//! reads `title` or `annotations`.
//!
//! The frontmatter's `prompts` key lists the prompts the prompt's Lua may
//! run with `execute`, by the names a [`PromptFinder`] finds them under.
//! [`Prompt::parse`] finds and parses every prompt those lists reach, so a
//! parsed prompt holds each of them ready to run too
//! ([`Prompt::linked`]), and no finder is asked again once a parse
//! returns.
//!
//! ## Invariants
//!
//! - May depend on: `runvil-engine-types` and `runvil-lua`.
//!   `cargo test -p build-xtask` enforces the product and container
//!   boundaries.

mod args;
pub mod detail;
mod error;
mod fence;
mod frontmatter;
mod prompt;
mod sections;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use args::ArgsSchema;
use error::Result;
pub use frontmatter::{Frontmatter, MAX_TOOL_ITERATIONS, RoleRequirements};
pub use prompt::{Block, BodyText, Prompt, PromptFinder, Section};

/// Returns the built-in Markdown reference for the Runvil prompt language.
#[must_use]
pub const fn engine_help() -> &'static str {
    include_str!("../../../docs/language.md")
}

/// Sorted `(global_name, markdown)` documentation pairs for every built-in
/// Engine Lua global (`engine/<name>`).
#[must_use]
pub const fn engine_global_docs() -> &'static [(&'static str, &'static str)] {
    ENGINE_GLOBAL_DOCS
}

const ENGINE_GLOBAL_DOCS: &[(&str, &str)] = &[
    ("args", include_str!("../../../docs/engine/args.md")),
    ("call", include_str!("../../../docs/engine/call.md")),
    ("execute", include_str!("../../../docs/engine/execute.md")),
    ("item", include_str!("../../../docs/engine/item.md")),
    ("json", include_str!("../../../docs/engine/json.md")),
    ("jump", include_str!("../../../docs/engine/jump.md")),
    ("log", include_str!("../../../docs/engine/log.md")),
    ("markdown", include_str!("../../../docs/engine/markdown.md")),
    ("messages", include_str!("../../../docs/engine/messages.md")),
    ("models", include_str!("../../../docs/engine/models.md")),
    ("prompt", include_str!("../../../docs/engine/prompt.md")),
    ("prose", include_str!("../../../docs/engine/prose.md")),
    ("require", include_str!("../../../docs/engine/require.md")),
    ("store", include_str!("../../../docs/engine/store.md")),
    ("sys", include_str!("../../../docs/engine/sys.md")),
    ("tasks", include_str!("../../../docs/engine/tasks.md")),
    ("tools", include_str!("../../../docs/engine/tools.md")),
    (
        "untrusted",
        include_str!("../../../docs/engine/untrusted.md"),
    ),
    ("var", include_str!("../../../docs/engine/var.md")),
];

#[cfg(test)]
mod tests;
