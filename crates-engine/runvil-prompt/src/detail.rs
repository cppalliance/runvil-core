//! Engine-only helpers in `runvil-prompt` for working with [`Prompt`],
//! [`TEXT_FIELD`], prompt error stamping, and `{{...}}` placeholder syntax.
//!
//! Reach for this module from Engine crates (such as `runvil-runtime`) that
//! already hold a parsed [`Prompt`] and need to validate caller or chain
//! arguments, inspect top-level sections or frontmatter key lines, attach
//! prompt context to a failure, or reuse the `{{...}}` placeholder syntax
//! helpers. For argument checking, section lookup, and error stamping, this
//! module is the only public path into those crate-internal helpers; it also
//! re-exports [`check_placeholder_path`], [`make_substitution_error`],
//! [`path_preview`], and [`placeholder_line`] from the private `placeholder`
//! module, which remains the single source of truth for their documentation.
//!
//! Pick something else outside the Engine: the `runvil-engine` facade never
//! re-exports `detail`, so external callers should use `runvil-engine` or the
//! top-level `runvil-prompt` API ([`Prompt`], [`crate::Frontmatter`],
//! [`crate::PromptFinder`]) instead.

use std::num::NonZeroU32;

use runvil_types::Error;

use crate::{Prompt, Section};

pub use crate::placeholder::{
    check_placeholder_path, make_substitution_error, path_preview, placeholder_line,
};

/// The argument name (`"text"`) declared by a prompt that omits the `args:`
/// frontmatter key, and the field name under which the Engine wraps a plain
/// string passed as a chain's arguments.
pub const TEXT_FIELD: &str = crate::args::TEXT_FIELD;

/// Parses raw JSON argument text `text` and validates it against `prompt`'s
/// `args` declaration, returning the normalized JSON object the run holds.
///
/// Choose this over [`accept_args_value`] when starting from unparsed JSON
/// text (such as serialized run arguments). When you already hold a
/// [`serde_json::Value`], call [`accept_args_value`] to avoid re-serializing
/// it.
///
/// The returned object keeps the caller's fields, fills each omitted declared
/// field's default, drops `null` on optional (non-required) fields so they are
/// treated as omitted and receive any declared default, and converts whole
/// numbers under an `integer` node to signed 64-bit integers. A prompt with no
/// `args:` key accepts one optional string named [`TEXT_FIELD`].
///
/// `prompt` is never mutated, so retrying with corrected input is safe.
///
/// # Errors
/// Returns an [`runvil_types::ErrorCode::ArgsInvalid`] failure with no file or
/// line location (`at` is `None`). Attach context yourself if needed before
/// surfacing it (note that [`with_prompt_context`] overwrites
/// [`runvil_types::ErrorFact::Name`] on non-internal errors).
///
/// [`runvil_types::ErrorFact::Reason`] is set to:
/// - `not_json`: `text` is not valid JSON (the parse error is attached as the
///   error cause; [`runvil_types::ErrorFact::Name`] is omitted).
/// - `not_an_object`: the parsed JSON value is not an object
///   ([`runvil_types::ErrorFact::Name`] is omitted).
/// - `required`, `type`, `enum`, or `undeclared`: the first failing field
///   fails validation (declared fields are checked in name order, then the
///   first undeclared key unless `additionalProperties` is `true`; a required
///   field given as `null` fails as `required`).
///   [`runvil_types::ErrorFact::Name`] holds the offending argument path,
///   such as `opts.depth` or `focus[1]`, with 0-based array indices.
pub fn accept_args(prompt: &Prompt, text: &str) -> Result<serde_json::Value, Error> {
    crate::args::accept(&prompt.frontmatter().args, text)
}

/// Validates an already-parsed JSON value `args` against `prompt`'s `args`
/// declaration, returning the normalized JSON object the executed chain holds.
///
/// Choose this over [`accept_args`] when you already hold a
/// [`serde_json::Value`], such as arguments a chain passes when executing
/// another prompt. When starting from raw JSON text, call [`accept_args`].
///
/// The returned object keeps the given fields, fills each omitted declared
/// field's default, drops `null` on optional (non-required) fields so they are
/// treated as omitted and receive any declared default, and converts whole
/// numbers under an `integer` node to signed 64-bit integers. A prompt with no
/// `args:` key accepts one optional string named [`TEXT_FIELD`].
///
/// `args` is taken by value, so the caller loses ownership of it on failure;
/// `prompt` is never mutated.
///
/// # Errors
/// Returns an [`runvil_types::ErrorCode::ArgsInvalid`] failure with no file or
/// line location (`at` is `None`). Attach context yourself if needed before
/// surfacing it (note that [`with_prompt_context`] overwrites
/// [`runvil_types::ErrorFact::Name`] on non-internal errors).
///
/// [`runvil_types::ErrorFact::Reason`] is set to:
/// - `not_an_object`: `args` is not a JSON object
///   ([`runvil_types::ErrorFact::Name`] is omitted).
/// - `required`, `type`, `enum`, or `undeclared`: the first failing field
///   fails validation (declared fields are checked in name order, then the
///   first undeclared key unless `additionalProperties` is `true`; a required
///   field given as `null` fails as `required`).
///   [`runvil_types::ErrorFact::Name`] holds the offending argument path,
///   such as `opts.depth` or `focus[1]`, with 0-based array indices.
pub fn accept_args_value(
    prompt: &Prompt,
    args: serde_json::Value,
) -> Result<serde_json::Value, Error> {
    crate::args::accept_value(&prompt.frontmatter().args, args)
}

/// Stamps a failure raised about an already-parsed prompt with its `file`,
/// prompt `name`, and formatted `prose`, matching the formatting
/// [`Prompt::parse`] applies to parse failures.
///
/// For [`runvil_types::ErrorCode::Internal`], the existing location is kept
/// untouched, [`runvil_types::ErrorFact::Name`] is not inserted, and `prose`
/// is set to the code's default prose.
///
/// For all other error codes, this calls `runvil_types::place(error, file, None)`
/// (filling `at.file` only when `error.at` is `Some` with an empty file,
/// preserving any non-empty file and span, and leaving `None` as `None`),
/// inserts `name` under [`runvil_types::ErrorFact::Name`] (overwriting any
/// existing `Name` fact, such as an argument path from [`accept_args`]), and
/// sets `prose` to `"{coordinates}: {message}. {code_prose}"` when `at` is
/// `Some` (where `{coordinates}` formats as `file:line` without column, using
/// `at.file` rather than `file` when `at` already has a non-empty file) or
/// `"{file}: {message}. {code_prose}"` when `at` is `None`.
#[must_use]
pub fn with_prompt_context(error: Error, name: &str, file: &str) -> Error {
    crate::error::with_prompt_context(error, Some(name), file)
}

/// Returns `prompt`'s top-level sections in file order: the preamble first
/// when present (content before the first section heading, after any ignored
/// leading H1 document title, when that content contains a `lua` fence),
/// followed by each heading at the body's shallowest section heading level.
///
/// Nested headings live under their parent [`Section`] rather than in this
/// slice. Returns an empty slice when the prompt has no top-level sections.
/// Reach for [`entry`] instead when you only need the starting section.
#[must_use]
pub fn sections(prompt: &Prompt) -> &[Section] {
    &prompt.sections
}

/// Returns `prompt`'s entry-point section: the first top-level section in file
/// order, or `None` when the prompt has no top-level sections.
///
/// Reach for this when you only need the section where execution starts; use
/// [`sections`] to inspect or count all top-level sections.
#[must_use]
pub fn entry(prompt: &Prompt) -> Option<&Section> {
    prompt.entry()
}

/// Returns the 1-based file line of the frontmatter's top-level `key` (such as
/// `uses` or `prompts`) when a single line declares it at column 0.
///
/// Returns `None` if no column-0 line declares `key`, or if more than one
/// column-0 line declares it. Because the line comes from a raw text scan of
/// the frontmatter (matching unquoted and single- or double-quoted keys at
/// column 0 followed by `:` and an ASCII space or tab, or end-of-line) rather
/// than the YAML parse, rely on it only for keys that actually decoded to a
/// value.
#[must_use]
pub fn key_line(prompt: &Prompt, key: &str) -> Option<NonZeroU32> {
    prompt.key_lines.get(key).copied()
}

/// Returns the 1-based file line of `role`'s declaration inside the
/// frontmatter's `models:` map, when present.
#[must_use]
pub fn model_key_line(prompt: &Prompt, role: runvil_types::ModelRole) -> Option<NonZeroU32> {
    prompt.model_key_lines.get(&role).copied()
}
