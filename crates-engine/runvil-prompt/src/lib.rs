//! Loads, validates, and compiles Runvil prompt files into ready-to-run
//! [`Prompt`] values without executing them, scheduling work, or performing
//! outside I/O.
//!
//! Reach for `runvil-prompt` inside Engine crates when you need to parse a
//! prompt file (YAML frontmatter, nested Markdown sections, `lua` fences, and
//! reachable linked prompts), inspect its [`Frontmatter`] or
//! [`ToolDescriptor`](runvil_types::ToolDescriptor), check its language
//! version, or read the embedded prompt language reference through
//! [`engine_help`] and [`engine_global_docs`]. Pick `runvil-markdown` when
//! you only need general source-preserving Markdown parsing, rendering,
//! heading shifting, section paths, or block selectors without prompt schemas
//! or Lua compilation. Pick `runvil-engine` when you are outside the Engine
//! or want to execute a prompt: it re-exports [`Prompt`], [`PromptFinder`],
//! [`engine_help`], and [`engine_global_docs`] at its root (and
//! [`Frontmatter`] and [`RoleRequirements`] under `prompt`), and adds the
//! run state machine that executes prompts and hands outside effects back to
//! the caller.
//!
//! ## Ordinary Path
//!
//! Supply a [`PromptFinder`] (any
//! `Fn(&str) -> Result<String, Error> + Send + Sync` implements it) and call
//! [`Prompt::parse`] with the root prompt's name.
//!
//! - **What happens automatically:** [`Prompt::parse`] finds and parses the
//!   root prompt, validates its frontmatter declarations and section rules,
//!   compiles every `lua` fence at load time, and follows every `prompts:`
//!   list transitively. Each reachable prompt name is requested at most once,
//!   so prompts may list each other without looping, and no finder is queried
//!   again after parsing returns.
//! - **What the caller does:** Call [`Prompt::check_version`] before running
//!   a prompt if you need to enforce that the root and each linked prompt
//!   declare the supported `runvil:` major version; [`Prompt::parse`] alone
//!   allows inspecting prompts without one or from other versions.
//!   Use [`Prompt::linked`] on the returned root prompt to inspect every
//!   reached prompt (each linked child's own `linked` iterator is empty).
//! - **On failure:** Parsing returns a structured [`Error`](runvil_types::Error)
//!   and produces no partial [`Prompt`]. See [`Prompt::parse`] for the
//!   failure codes and how finder error locations are annotated. This crate
//!   never writes files or executes Lua, so retrying is safe whenever the
//!   caller's [`PromptFinder`] has no conflicting side effects.
//!
//! ## Prompt File Model
//!
//! A prompt is one Markdown file: YAML frontmatter, then a body. When the
//! first Markdown element in the body is a non-empty H1 heading, the parser
//! ignores it as the document title and refuses any later H1 in that body.
//! Every remaining heading starts a section, and the body's shallowest
//! section heading level is its top level. The preamble (content before the
//! first section heading, after any ignored leading H1) is the first
//! top-level section when it holds a `lua` fence, and commentary otherwise.
//! Sections nest recursively one heading level deeper at a time through H6.
//! Each section's content is an alternating sequence of exact `lua` fences
//! and prose ([`Block`]); a section with a prologue, prose, and an epilog
//! is `[Lua, Prose, Lua]`.
//!
//! Prose capture follows the pending-Markdown model: Markdown accumulates
//! from the preamble's start (after any ignored leading H1) and after each
//! heading or `lua` fence, and each prose block is the pending buffer
//! consumed by the following `lua` fence. A thematic break (`---`) resets
//! that pending buffer without becoming part of the prose or affecting
//! control flow, so content below a break parses and runs normally. Prose
//! without a following `lua` fence (in prose-only sections or after the final
//! `lua` fence) produces no unpaired-prose error and is unused by a following
//! Lua block, while non-empty trailing text is still kept as a `Block::Prose`
//! and validated for `{{...}}` placeholders (so invalid placeholders fail
//! with `ErrorCode::Substitution`).
//!
//! ## Frontmatter Highlights
//!
//! [`Frontmatter`] accepts only its declared schema keys and rejects unknown
//! keys:
//!
//! - `args` declares the one JSON object a caller passes to the prompt as a
//!   subset of JSON Schema. For the executor, [`detail::accept_args`] checks
//!   the JSON text of a run's arguments and [`detail::accept_args_value`]
//!   checks the JSON value a chain passes when executing the prompt.
//! - `name`, `title`, `description`, `args`, and `annotations` build the
//!   prompt's [`ToolDescriptor`](runvil_types::ToolDescriptor) for publishing
//!   it as a tool ([`Frontmatter::tool_info`]). The Engine never reads
//!   `title` or `annotations`.
//! - `prompts` lists the prompts this prompt's Lua may run with `execute`,
//!   using the names a [`PromptFinder`] resolves.
//!
//! ## Invariants
//!
//! - Workspace dependencies are `runvil-types`, `runvil-engine-types`, and
//!   `runvil-lua`. `cargo test -p build-xtask` enforces the Engine product
//!   boundary and forbidden async, HTTP, and entropy dependencies. External
//!   `[dependencies]` in `Cargo.toml` are `indexmap`, `pulldown-cmark`,
//!   `serde`, `serde_json`, `serde_path_to_error`, and `serde-saphyr`.
//!   The build uses `serde`, `serde_json`, and `serde-saphyr` to validate and embed the Markdown help
//!   pages.
//! - Every `lua` fence and reachable linked prompt compiles at load time, so
//!   no [`PromptFinder`] is queried once [`Prompt::parse`] returns.
//! - The `test-support` feature exposes `test_support` for companion crates'
//!   `[dev-dependencies]` only; `cargo test -p build-xtask` guards against
//!   leaking it into production dependency graphs.

mod args;
pub mod detail;
mod error;
mod fence;
mod frontmatter;
mod placeholder;
mod prompt;
mod sections;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use error::Result;
pub use frontmatter::{Frontmatter, MAX_TOOL_ITERATIONS, RoleRequirements};
pub use prompt::{Block, BodyText, Prompt, PromptFinder, Section};
pub use runvil_models::{
    ModelCapability, ModelDeclarationSite, ModelRequirement, ModelRequirements,
};

/// Returns the embedded Markdown body of the Runvil prompt language reference
/// manual index (`help/manual/index.md`).
///
/// Use this when you need the prompt language overview page without reading
/// from disk at runtime. Frontmatter is stripped and validated at build time,
/// so the returned `'static` slice starts with the Markdown content. For
/// per-global Lua reference pages, call [`engine_global_docs`].
#[must_use]
pub const fn engine_help() -> &'static str {
    include_str!(concat!(env!("OUT_DIR"), "/manual/index.md"))
}

/// Returns the embedded Markdown body for every built-in Engine Lua global
/// as `(global_name, markdown)` pairs, sorted alphabetically by `global_name`.
///
/// Use this to look up or serve reference pages (`reference/<name>`) for the
/// 19 built-in globals (`args` through `var`) without reading from disk at
/// runtime. Each page's frontmatter is stripped and validated at build time.
/// For the prompt language overview page, call [`engine_help`].
#[must_use]
pub const fn engine_global_docs() -> &'static [(&'static str, &'static str)] {
    ENGINE_GLOBAL_DOCS
}

const ENGINE_GLOBAL_DOCS: &[(&str, &str)] = &[
    (
        "args",
        include_str!(concat!(env!("OUT_DIR"), "/reference/args.md")),
    ),
    (
        "call",
        include_str!(concat!(env!("OUT_DIR"), "/reference/call.md")),
    ),
    (
        "execute",
        include_str!(concat!(env!("OUT_DIR"), "/reference/execute.md")),
    ),
    (
        "item",
        include_str!(concat!(env!("OUT_DIR"), "/reference/item.md")),
    ),
    (
        "json",
        include_str!(concat!(env!("OUT_DIR"), "/reference/json.md")),
    ),
    (
        "jump",
        include_str!(concat!(env!("OUT_DIR"), "/reference/jump.md")),
    ),
    (
        "log",
        include_str!(concat!(env!("OUT_DIR"), "/reference/log.md")),
    ),
    (
        "markdown",
        include_str!(concat!(env!("OUT_DIR"), "/reference/markdown.md")),
    ),
    (
        "messages",
        include_str!(concat!(env!("OUT_DIR"), "/reference/messages.md")),
    ),
    (
        "models",
        include_str!(concat!(env!("OUT_DIR"), "/reference/models.md")),
    ),
    (
        "prompt",
        include_str!(concat!(env!("OUT_DIR"), "/reference/prompt.md")),
    ),
    (
        "prose",
        include_str!(concat!(env!("OUT_DIR"), "/reference/prose.md")),
    ),
    (
        "require",
        include_str!(concat!(env!("OUT_DIR"), "/reference/require.md")),
    ),
    (
        "store",
        include_str!(concat!(env!("OUT_DIR"), "/reference/store.md")),
    ),
    (
        "sys",
        include_str!(concat!(env!("OUT_DIR"), "/reference/sys.md")),
    ),
    (
        "tasks",
        include_str!(concat!(env!("OUT_DIR"), "/reference/tasks.md")),
    ),
    (
        "tools",
        include_str!(concat!(env!("OUT_DIR"), "/reference/tools.md")),
    ),
    (
        "untrusted",
        include_str!(concat!(env!("OUT_DIR"), "/reference/untrusted.md")),
    ),
    (
        "var",
        include_str!(concat!(env!("OUT_DIR"), "/reference/var.md")),
    ),
];

#[cfg(test)]
mod tests;
