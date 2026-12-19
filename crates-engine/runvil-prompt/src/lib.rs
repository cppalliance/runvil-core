//! Loads a prompt file: its frontmatter, its Markdown structure, and its Lua.
//!
//! A prompt is one markdown file: YAML frontmatter, then a body. Every
//! heading in the body starts a section, and the body's shallowest heading
//! level is its top level. The preamble, the content before the first
//! heading, is the first top-level section when it holds a `lua` fence, and
//! commentary otherwise. A section's content is an alternating sequence of
//! exact `lua` fences and prose ([`Block`]). Sections nest recursively, each
//! heading one level deeper than its parent, through H6. A section with a
//! prologue, prose, and an epilog is exactly `[Lua, Prose, Lua]`.
//!
//! Prose capture follows the pending-Markdown model: Markdown accumulates
//! from the body's start and after each heading or ordinary `lua` fence, and each prose block is the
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

#[cfg(test)]
mod tests;
