//! Parsed prompt model ([`Prompt`], [`Section`], [`Block`], [`BodyText`]),
//! source lookup ([`PromptFinder`]), and loading ([`Prompt::parse`]).
//!
//! Reach for these items to load a Runvil prompt file and its reachable
//! `prompts:` entries through a caller-supplied finder, validate its `runvil:`
//! language major version, or inspect its identity, raw source, frontmatter,
//! and tool descriptor without running Lua or performing outside I/O. Engine
//! crates traverse the section tree below [`Prompt`] through
//! [`crate::detail`].
//!
//! This module is private and its public items are re-exported at the crate
//! root. Outside the Engine, use `runvil-engine` (which re-exports [`Prompt`]
//! and [`PromptFinder`] alongside execution) instead of this crate directly.
//! For general source-preserving Markdown parsing without prompt schemas or
//! Lua compilation, pick `runvil-markdown`.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use runvil_lua::LuaProgram;
use runvil_models::{DeclarationIssue, ModelRequirements, merge_requirements};
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelRole, ToolDescriptor, make_failure_error, place, with_fact,
};

use crate::frontmatter::{PROMPTS_KEY, SplitSource};
use crate::sections::{PromptBody, SectionWalker};
use crate::{Frontmatter, error, frontmatter};

/// Supplies a prompt's raw UTF-8 source text for a given lookup name.
///
/// Implement this trait to decouple [`Prompt::parse`] from how prompts are
/// stored (disk, memory, or embedded assets). Any
/// `Fn(&str) -> Result<String, Error> + Send + Sync` implements it
/// automatically, so a test or a caller loading from a closure needs no
/// wrapper type.
///
/// The `name` passed to [`find`](Self::find) (such as `research.md`) becomes
/// the prompt's identity in [`Prompt::file`], deduplication across `prompts:`
/// lists, and parse diagnostics. [`Prompt::parse`] queries the finder at most
/// once per reachable name and never calls it again after returning.
pub trait PromptFinder: Send + Sync {
    /// Returns the full UTF-8 source text of the prompt named `name`, or an
    /// [`Error`] explaining why it could not be found or read.
    ///
    /// Preserve the source as stored, including frontmatter and any byte order
    /// mark, original line endings, and trailing whitespace; [`Prompt::source`]
    /// returns it verbatim.
    ///
    /// # Errors
    /// Return a structured [`Error`] when `name` cannot be resolved or read.
    /// [`Prompt::parse`] returns a root lookup error unchanged. For a listed
    /// prompt, `Internal` errors pass through unchanged; other errors keep an
    /// existing location's coordinates (filling its filename only if empty), or
    /// receive the listing prompt's `prompts:` line when the error has no
    /// location and a single column-0 line declares that key.
    fn find(&self, name: &str) -> Result<String, Error>;
}

/// Lets any `Fn(&str) -> Result<String, Error> + Send + Sync` act as a
/// [`PromptFinder`], so callers and tests with simple lookup logic need no
/// dedicated struct.
impl<Func> PromptFinder for Func
where
    Func: Fn(&str) -> Result<String, Error> + Send + Sync,
{
    fn find(&self, name: &str) -> Result<String, Error> {
        self(name)
    }
}

/// A shared slice of a prompt's normalized body text, backed by one `Arc<str>`
/// allocation. Normalization converts CRLF and lone CR to LF and strips a
/// single trailing `\n` from the body.
///
/// Cloning a `BodyText` clones only the `Arc` pointer and byte range rather
/// than copying the substring. Equality (`PartialEq`, `Eq`, `PartialEq<str>`,
/// `PartialEq<&str>`), `AsRef<str>`, and `Debug` all compare or format the
/// covered slice returned by [`as_str`](Self::as_str), ignoring pointer
/// identity and surrounding buffer contents.
#[derive(Clone)]
pub struct BodyText {
    text: Arc<str>,
    range: Range<usize>,
}

impl BodyText {
    /// Returns the text slice this `BodyText` covers.
    ///
    /// Choose this (or `AsRef<str>`) for immediate reading or comparison;
    /// choose [`shared`](Self::shared) when a holder needs to retain the text
    /// beyond the borrow of `&self` without copying it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text[self.range.clone()]
    }

    /// Returns a cloned `Arc<str>` handle to the shared backing text together
    /// with the byte range covered by this `BodyText`.
    ///
    /// Choose this over [`as_str`](Self::as_str) when storing the slice across
    /// ownership boundaries without copying the underlying string.
    #[must_use]
    pub fn shared(&self) -> (Arc<str>, Range<usize>) {
        (Arc::clone(&self.text), self.range.clone())
    }

    /// Locates `part` inside `text` by its byte offset.
    ///
    /// Returns `None` when `part` is not a subslice of `text`.
    #[must_use]
    pub(crate) fn within(text: &Arc<str>, part: &str) -> Option<BodyText> {
        let start = part.as_ptr().addr().checked_sub(text.as_ptr().addr())?;
        let end = start.checked_add(part.len())?;
        (end <= text.len()).then(|| BodyText {
            text: Arc::clone(text),
            range: start..end,
        })
    }

    /// A whole owned string, for synthetic sections in test support.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(crate) fn from_owned(text: String) -> BodyText {
        let range = 0..text.len();
        BodyText {
            text: Arc::from(text),
            range,
        }
    }
}

impl PartialEq for BodyText {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for BodyText {}

impl PartialEq<str> for BodyText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for BodyText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl AsRef<str> for BodyText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for BodyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        <str as fmt::Debug>::fmt(self.as_str(), f)
    }
}

/// One element in a [`Section`]'s ordered block sequence: either a compiled
/// `lua` fence or captured author prose.
///
/// Marked `#[non_exhaustive]` so additional block kinds can be added later
/// without breaking exhaustive matches.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Block {
    /// An exact `lua` fenced code block compiled into a [`LuaProgram`] at
    /// parse time.
    ///
    /// Both the opening line and closing line must pass the strict Lua fence
    /// rules enforced during [`Prompt::parse`].
    Lua(LuaProgram),
    /// Author prose captured as pending Markdown inside a section.
    ///
    /// Each block holds the Markdown accumulated since the nearest preceding
    /// heading, `lua` fence, thematic break, or preamble start (after any
    /// ignored leading H1 document title), trimmed of leading and trailing
    /// whitespace. Every `{{...}}` placeholder in it is syntax-checked at
    /// parse time, honoring `\{`, `\}`, and `\\` escapes when scanning prose
    /// (a backslash consumes itself and escapes only the single following
    /// character) and rejecting `prose` as a root segment (`{{prose}}` and
    /// `{{prose.*}}`).
    ///
    /// Before a `lua` fence, the executor installs this block as that Lua
    /// block's lazy `prose` template. In a section with no `lua` fence, one
    /// `Prose` block is still produced (even when trimmed to empty). Non-empty
    /// prose after a section's final `lua` fence is retained here and
    /// syntax-checked, though control flow ignores text after the final fence.
    #[non_exhaustive]
    Prose {
        /// Captured Markdown slice, trimmed of leading and trailing
        /// whitespace. May be empty when a section contains no `lua` fence or
        /// only whitespace and thematic breaks precede a non-leading fence.
        text: BodyText,
        /// The 1-based line number in the prompt file where `text` starts.
        line: NonZeroU32,
    },
}

/// One node in a prompt's parsed section tree: a heading (or implicit
/// preamble), its ordered blocks, nested child sections, and raw Markdown.
/// Engine crates reach `Section` values through [`crate::detail::sections`]
/// and [`crate::detail::entry`].
///
/// Content before the body's first section heading (after any ignored leading
/// non-empty H1 document title) becomes a top-level `Section` only when it
/// contains at least one `lua` fence. That preamble section has an empty
/// [`name`](Self::name), no [`children`](Self::children), and a
/// [`level`](Self::level) equal to the body's shallowest section heading level
/// (or 1 when the body has no section headings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The heading text (the section's address), empty for the preamble.
    pub(crate) name: String,
    /// The heading level, 1 through 6.
    pub(crate) level: u8,
    /// Ordered lua/prose blocks for this section.
    pub(crate) blocks: Vec<Block>,
    /// Child sections nested under this one (deeper heading levels).
    pub(crate) children: Vec<Section>,
    /// The section's own raw Markdown, without its heading or children.
    pub(crate) markdown: BodyText,
    /// The 1-based line of the prompt file that `markdown` starts on.
    pub(crate) markdown_line: NonZeroU32,
}

impl Section {
    /// Returns the section's heading text (its address), trimmed, with each
    /// soft or hard line break normalized to a single space.
    ///
    /// Returns `""` for the implicit preamble section.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the heading level of this section (1 through 6).
    ///
    /// For the implicit preamble section, this is the body's shallowest
    /// section heading level, or 1 when the body has no section headings.
    #[must_use]
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Returns the ordered [`Block::Lua`] and [`Block::Prose`] elements
    /// belonging directly to this section, excluding nested child sections.
    #[must_use]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Returns the child sections nested directly under this one, in file
    /// order.
    ///
    /// Each child sits one heading level deeper than this section's
    /// [`level`](Self::level). The preamble section always has no children.
    #[must_use]
    pub fn children(&self) -> &[Section] {
        &self.children
    }

    /// Returns this section's own raw Markdown as a `&str`: from just after
    /// its heading (or the preamble start) up to the next heading of any
    /// level, with leading blank lines and trailing whitespace trimmed.
    ///
    /// Excludes the heading line itself and nested child sections. Choose
    /// [`markdown_text`](Self::markdown_text) instead when you need a
    /// [`BodyText`] handle to share without copying.
    #[must_use]
    pub fn markdown(&self) -> &str {
        self.markdown.as_str()
    }

    /// Returns this section's own raw Markdown as a [`BodyText`] view into the
    /// shared prompt body.
    ///
    /// Choose this over [`markdown`](Self::markdown) when a holder needs to
    /// call [`BodyText::shared`] to retain the text without copying it.
    #[must_use]
    pub fn markdown_text(&self) -> &BodyText {
        &self.markdown
    }

    /// Returns the 1-based line number in the prompt file where this section's
    /// raw Markdown ([`markdown`](Self::markdown)) starts.
    #[must_use]
    pub fn markdown_line(&self) -> NonZeroU32 {
        self.markdown_line
    }

    /// Returns the first block as a [`LuaProgram`] when it is [`Block::Lua`],
    /// or `None` otherwise.
    ///
    /// When a section holds a single [`Block::Lua`] block, this returns it and
    /// [`epilog`](Self::epilog) returns `None`. Available only under
    /// `cfg(test)` or the `test-support` feature.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn prologue(&self) -> Option<&LuaProgram> {
        match self.blocks.first() {
            Some(Block::Lua(program)) => Some(program),
            _ => None,
        }
    }

    /// Returns the text of the last [`Block::Prose`] in this section, or `""`
    /// when the section has no prose block.
    ///
    /// Available only under `cfg(test)` or the `test-support` feature.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn prose(&self) -> &str {
        self.blocks
            .iter()
            .rev()
            .find_map(|block| match block {
                Block::Prose { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or("")
    }

    /// Returns the last block as a [`LuaProgram`] when it is [`Block::Lua`]
    /// and not the section's sole block, or `None` otherwise.
    ///
    /// A lone [`Block::Lua`] block counts as a [`prologue`](Self::prologue),
    /// not an epilog. Available only under `cfg(test)` or the `test-support`
    /// feature.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn epilog(&self) -> Option<&LuaProgram> {
        match self.blocks.as_slice() {
            [Block::Lua(_)] => None,
            [.., Block::Lua(program)] => Some(program),
            _ => None,
        }
    }
}

/// The finder's name and original text. Only the name identifies the file
/// in prompt comparisons and debug output.
struct PromptFile {
    name: String,
    source: String,
}

impl PartialEq for PromptFile {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for PromptFile {}

impl fmt::Debug for PromptFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(f)
    }
}

/// A fully parsed and compiled prompt file, ready for inspection or
/// execution.
///
/// One instance holds the prompt's lookup name ([`file`](Self::file)), exact
/// original UTF-8 text ([`source`](Self::source)), validated frontmatter
/// ([`frontmatter`](Self::frontmatter)), compiled section tree, and - on the
/// root prompt returned by [`Prompt::parse`] - every transitively reached
/// prompt ([`linked`](Self::linked)) and merged
/// [`model_requirements`](Self::model_requirements).
///
/// Construct a `Prompt` with [`Prompt::parse`]. Call
/// [`check_version`](Self::check_version) before running it if you need to
/// require the supported `runvil:` major version. `PartialEq` and `Eq` compare
/// the prompt's lookup name (ignoring raw `source` text differences when the
/// name matches) along with `frontmatter`, `sections`, `key_lines`,
/// `model_requirements`, and `linked`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    file: Arc<PromptFile>,
    /// The parsed YAML frontmatter.
    pub(crate) frontmatter: Frontmatter,
    /// The top-level sections in file order: the preamble first, when the
    /// prompt has one, then each heading at the body's shallowest level.
    pub(crate) sections: Vec<Section>,
    /// The file line of each top-level frontmatter key that exactly one
    /// line declares, by the key's name; the Engine reaches it through
    /// [`crate::detail::key_line`].
    pub(crate) key_lines: BTreeMap<String, NonZeroU32>,
    /// The file line of each role entry declared under `models:`; the Engine
    /// reaches it through [`crate::detail::model_key_line`].
    pub(crate) model_key_lines: BTreeMap<ModelRole, NonZeroU32>,
    /// Merged model requirements across this prompt and every reachable linked
    /// prompt. Computed once on the root prompt returned by [`Prompt::parse`].
    pub(crate) model_requirements: ModelRequirements,
    /// Every other prompt the `prompts:` lists reach from this one, by the
    /// name it was found under. Only the prompt a parse returns holds any:
    /// the table of each prompt in it is empty.
    pub(crate) linked: BTreeMap<String, Arc<Prompt>>,
}

const SUPPORTED_MAJOR: u32 = 0;

impl Prompt {
    /// Checks that this prompt and every prompt yielded by
    /// [`linked`](Self::linked) declares the supported `runvil:` major version
    /// (0).
    ///
    /// Call this before executing a prompt. [`Self::parse`] intentionally
    /// skips version enforcement so callers can parse and inspect prompts
    /// targeting other language versions. Prompts are checked in one pass, the
    /// root first and then linked prompts in lookup-name order, stopping at the
    /// first failure. `self` is never mutated, so calling this again is safe.
    ///
    /// # Errors
    /// Returns `StructureInvalid` when a prompt omits the `runvil:`
    /// frontmatter key, with [`ErrorFact::Name`] and [`ErrorFact::Path`] set,
    /// no source span (`at` is `None`), and prose advising the author to add
    /// `runvil: 0` to the frontmatter.
    ///
    /// Returns `UnsupportedVersion` at the first prompt declaring a `runvil:`
    /// major version other than 0, placed on that prompt's [`file`](Self::file)
    /// and its `runvil` line when a single column-0 line declares that key,
    /// with [`ErrorFact::Name`] and formatted prose attached.
    pub fn check_version(&self) -> Result<(), Error> {
        for prompt in std::iter::once(self).chain(self.linked().map(Arc::as_ref)) {
            let file = prompt.file();
            let failure = match prompt.frontmatter().runvil() {
                Some(SUPPORTED_MAJOR) => continue,
                Some(other) => place(
                    make_failure_error(
                        ErrorCode::UnsupportedVersion,
                        format!(
                            "unsupported runvil version: {other} (this build supports major {SUPPORTED_MAJOR})"
                        ),
                    ),
                    file,
                    crate::detail::key_line(prompt, "runvil"),
                ),
                None => {
                    let message = "not a runvil prompt: no runvil version";
                    let mut error = crate::detail::with_prompt_context(
                        make_failure_error(ErrorCode::StructureInvalid, message),
                        prompt.frontmatter().name(),
                        file,
                    );
                    error.prose = format!(
                        "{file}: {message}. Add `runvil: {SUPPORTED_MAJOR}` to the frontmatter."
                    );
                    return Err(with_fact(error, ErrorFact::Path, file));
                }
            };
            return Err(crate::detail::with_prompt_context(
                failure,
                prompt.frontmatter().name(),
                file,
            ));
        }
        Ok(())
    }

    /// Returns the lookup name this prompt was found under: the `name` passed
    /// to [`Prompt::parse`] for the root prompt, or the `prompts:` entry that
    /// named a linked prompt.
    ///
    /// Diagnostics located in this prompt use this string as their file name.
    #[must_use]
    pub fn file(&self) -> &str {
        &self.file.name
    }

    /// Returns the exact UTF-8 text [`PromptFinder::find`] supplied for
    /// [`file`](Self::file), including frontmatter, any byte order mark,
    /// original line endings, and trailing whitespace.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.file.source
    }

    /// Returns the validated [`Frontmatter`] decoded from this prompt's YAML
    /// header.
    #[must_use]
    pub fn frontmatter(&self) -> &Frontmatter {
        &self.frontmatter
    }

    /// Returns the unified [`ToolDescriptor`] describing this prompt as a
    /// callable tool, built from its `name`, `title`, `description`, `args`,
    /// and `annotations` frontmatter keys.
    ///
    /// Delegates to [`Frontmatter::tool_info`].
    #[must_use]
    pub fn tool_info(&self) -> &Arc<ToolDescriptor> {
        self.frontmatter.tool_info()
    }

    /// Iterates over every other prompt reached transitively through
    /// `prompts:` lists from this prompt, in name order.
    ///
    /// Each reachable prompt appears once, already parsed and compiled, with
    /// its [`file`](Self::file) set to the `prompts:` entry that named it.
    ///
    /// [`Prompt::parse`] stores all linked prompts exclusively on the returned
    /// root prompt; calling `linked` on any prompt yielded by this iterator
    /// returns an empty iterator. Transitive reachability also does not grant
    /// execution permission: during a run, each prompt's Lua may `execute`
    /// only the names in its own [`Frontmatter::prompts`] list.
    pub fn linked(&self) -> impl Iterator<Item = &Arc<Prompt>> {
        self.linked.values()
    }

    /// Returns the merged [`ModelRequirements`] across this prompt and every
    /// reachable linked prompt.
    ///
    /// Computed once on the root prompt returned by [`Prompt::parse`].
    #[must_use]
    pub fn model_requirements(&self) -> &ModelRequirements {
        &self.model_requirements
    }

    /// The entry-point section: the first top-level section in file order;
    /// the Engine reaches it through [`crate::detail::entry`].
    #[must_use]
    pub(crate) fn entry(&self) -> Option<&Section> {
        self.sections.first()
    }

    /// Loads the prompt named `name` through `finder`, validates its
    /// frontmatter, headings, strict `lua` fences, and `{{...}}` prose
    /// placeholders, compiles every `lua` fence, and transitively loads every
    /// prompt reachable through `prompts:` lists.
    ///
    /// Linked prompts are discovered breadth-first in `prompts:` list order,
    /// looked up by their exact entry string, and deduplicated by lookup name
    /// (including `name` itself). Prompts may therefore list each other
    /// without looping, `finder` is queried at most once per reachable name,
    /// and no finder is called again after `parse` returns. All reached
    /// prompts are stored on the returned root prompt and exposed via
    /// [`Prompt::linked`].
    ///
    /// `parse` does not enforce the `runvil:` major version so callers can
    /// inspect prompts targeting other versions; call
    /// [`check_version`](Self::check_version) before running the prompt. On
    /// failure, no partial `Prompt` is returned and no Runvil state is
    /// mutated, so retrying is safe whenever `finder` has no conflicting side
    /// effects.
    ///
    /// # Errors
    /// Returns the finder's error for `name` unchanged. For a listed prompt,
    /// `Internal` errors also pass through unchanged; other finder errors
    /// keep an existing location's coordinates (filling its filename only if
    /// empty), or point to the listing prompt's `prompts:` line when the error
    /// has no location and a single column-0 line declares that key. A listed
    /// prompt that fails to parse stops loading and returns its own error,
    /// located in the listed prompt.
    ///
    /// Otherwise returns an [`Error`] with prompt context attached (except
    /// `Internal`, which keeps no prompt `Name` fact and uses the default
    /// `Internal` prose) and one of these codes:
    ///
    /// - `FrontmatterInvalid` when neither an opening `---` header nor a
    ///   trailing column-0 `yaml` fence is present, a `---` header or trailing
    ///   `yaml` fence is unclosed or has a malformed closing line, the YAML
    ///   fails to decode, or [`Frontmatter`] rejects a key or value (see
    ///   [`Frontmatter`] for accepted keys and rules).
    /// - `StructureInvalid` when a heading skips a level (such as an H4
    ///   directly under an H2, or a first heading deeper than a later one),
    ///   an extra H1 heading follows a leading H1 document title, a heading
    ///   is empty, or two sibling sections share the same name.
    /// - `FenceInvalid` when anywhere in the body a fence or line breaks one
    ///   of the four strict Lua fence rules:
    ///   - Label: a fence whose label starts with `lua` (case-insensitive)
    ///     other than exact `lua` (non-`lua` fences are allowed).
    ///   - Opener: a `lua` fence whose opening line is not exactly three
    ///     backticks plus `lua` at column 0 with no trailing whitespace.
    ///   - Closer: a `lua` fence whose closing line is not exactly three
    ///     backticks at column 0 with no trailing whitespace (or is left
    ///     unclosed).
    ///   - Lookalike: a line outside any Markdown fence starting with
    ///     optional spaces or tabs, three or more backticks or tildes,
    ///     optional spaces or tabs, and `lua` (case-insensitive).
    /// - `Substitution` when a prose block contains an invalid `{{...}}`
    ///   placeholder (scanning honors `\{`, `\}`, and `\\` escapes, where a
    ///   backslash consumes itself and escapes only the single following
    ///   character): unclosed `{{`, whitespace inside delimiters, empty
    ///   segment, bare `{{var}}` or `{{sys}}`, or `prose` as a root segment
    ///   (`{{prose}}` or `{{prose.*}}`).
    /// - `LuaCompile` when a `lua` fence fails to compile as Lua.
    /// - `Internal` when a parser invariant breaks or the Lua compiler cannot
    ///   start.
    pub fn parse(finder: &dyn PromptFinder, name: &str) -> Result<Prompt, Error> {
        let source = finder.find(name)?;
        let mut prompt = Self::parse_source(source, name)?;
        prompt.linked = Self::parse_linked(finder, &prompt)?;
        prompt.model_requirements = Self::collect_model_requirements(&prompt)?;
        Ok(prompt)
    }

    /// Merges `models:` declarations across `root` and every reachable linked
    /// prompt, rejecting incompatible shapes or bounds, conflicting `thinking`, disagreeing `fallback`,
    /// undeclared non-default fallback targets, and fallback cycles.
    fn collect_model_requirements(root: &Prompt) -> Result<ModelRequirements, Error> {
        let declarations = std::iter::once(root)
            .chain(root.linked().map(Arc::as_ref))
            .flat_map(|prompt| {
                prompt
                    .frontmatter()
                    .models()
                    .iter()
                    .map(move |(role, req)| {
                        req.declaration(
                            role,
                            prompt.file(),
                            prompt
                                .model_key_lines
                                .get(role)
                                .copied()
                                .or_else(|| prompt.key_lines.get("models").copied()),
                        )
                    })
            });
        merge_requirements(declarations).map_err(|failure| {
            let site = failure.site;
            let coordinates = |s: &runvil_models::ModelDeclarationSite| {
                s.line().map_or_else(
                    || s.file().to_owned(),
                    |line| format!("{}:{line}", s.file()),
                )
            };
            let role = failure.role;
            let here = coordinates(&site);
            let message = match failure.issue {
                DeclarationIssue::Shape { first, multiple } => format!(
                    "conflicting shape for role `{role}`: {here} declares `multiple: {multiple}` but {} declares `multiple: {}`",
                    coordinates(&first), !multiple
                ),
                DeclarationIssue::Disjoint { min: (min, lower), max: (max, upper) } => format!(
                    "incompatible counts for role `{role}`: {} requires min {min} but {} allows max {max}",
                    coordinates(&lower), coordinates(&upper)
                ),
                DeclarationIssue::ListTarget(target, other) => format!(
                    "role `{role}` at {here} requires a scalar fallback but `{target}` at {} is a list",
                    coordinates(&other)
                ),
                DeclarationIssue::Thinking { first, requested } => format!(
                    "conflicting thinking requirement for role `{role}`: {here} sets `thinking: {requested}` but {} sets `thinking: {}`",
                    coordinates(&first), !requested
                ),
                DeclarationIssue::Fallback { first, previous, requested } => {
                    let describe = |target: Option<ModelRole>| {
                        target.map_or_else(|| "none".to_owned(), |r| format!("`{r}`"))
                    };
                    format!(
                        "conflicting fallback declaration for role `{role}`: {here} declares fallback {} but {} declares fallback {}",
                        describe(requested), coordinates(&first), describe(previous)
                    )
                }
                DeclarationIssue::Invalid(issue) => {
                    frontmatter::declaration_message(&role, issue)
                }
                DeclarationIssue::Unknown(target) => format!(
                    "role `{role}` declared at {here} specifies fallback `{target}`, which is not declared in this prompt graph"
                ),
                DeclarationIssue::Cycle(roles) => {
                    let cycle = roles.iter().map(ModelRole::as_str).collect::<Vec<_>>().join(" -> ");
                    format!("cyclic model fallback for role `{role}` at {here}: {cycle}")
                }
            };
            let prompt = root.linked.get(site.file()).map_or(root, Arc::as_ref);
            let err = place(
                make_failure_error(ErrorCode::FrontmatterInvalid, message),
                site.file(),
                site.line(),
            );
            error::with_prompt_context(err, Some(prompt.frontmatter().name()), site.file())
        })
    }

    /// Finds and parses every prompt the `prompts:` lists reach from
    /// `main`, each once: the prompts `main` lists, in list order, then
    /// the prompts each of those lists, in the order the parse reached
    /// them.
    fn parse_linked(
        finder: &dyn PromptFinder,
        main: &Prompt,
    ) -> Result<BTreeMap<String, Arc<Prompt>>, Error> {
        let mut linked = BTreeMap::new();
        let mut unread = VecDeque::new();
        Self::parse_listed(finder, main, main, &mut linked, &mut unread)?;
        while let Some(lister) = unread.pop_front() {
            Self::parse_listed(finder, main, &lister, &mut linked, &mut unread)?;
        }
        Ok(linked)
    }

    /// Finds and parses each prompt `lister` lists that is neither `main`
    /// nor in `linked`, adds it to `linked`, and queues it on `unread` for
    /// its own list.
    fn parse_listed(
        finder: &dyn PromptFinder,
        main: &Prompt,
        lister: &Prompt,
        linked: &mut BTreeMap<String, Arc<Prompt>>,
        unread: &mut VecDeque<Arc<Prompt>>,
    ) -> Result<(), Error> {
        let line = lister.key_lines.get(PROMPTS_KEY).copied();
        for name in lister.frontmatter.prompts() {
            if name == main.file() || linked.contains_key(name) {
                continue;
            }
            let source = finder
                .find(name)
                .map_err(|error| place(error, lister.file(), line))?;
            let prompt = Arc::new(Self::parse_source(source, name)?);
            linked.insert(name.clone(), Arc::clone(&prompt));
            unread.push_back(prompt);
        }
        Ok(())
    }

    /// Parses `source`, the source of the prompt `file`, and adds the
    /// prompt's context to a failure.
    fn parse_source(source: String, file: &str) -> Result<Prompt, Error> {
        let (frontmatter, split) = frontmatter::parse_frontmatter(&source)
            .map_err(|error| error::with_prompt_context(error, None, file))?;
        let sections = Self::parse_body(&split, file)
            .map_err(|error| error::with_prompt_context(error, Some(frontmatter.name()), file))?;

        Ok(Prompt {
            frontmatter,
            sections,
            key_lines: split.key_lines,
            model_key_lines: split.model_key_lines,
            model_requirements: ModelRequirements::default(),
            file: Arc::new(PromptFile {
                name: file.to_owned(),
                source,
            }),
            linked: BTreeMap::new(),
        })
    }

    fn parse_body(split: &SplitSource<'_>, file: &str) -> crate::Result<Vec<Section>> {
        let shared = split.shared_body();
        let (body, headings) = PromptBody::scan(&shared, split.frontmatter_lines, file)?;
        let top = headings.iter().map(|h| h.level).min().unwrap_or(1);
        let mut walker = SectionWalker::new(body, &headings);
        let mut sections: Vec<Section> = walker.build_preamble(top)?.into_iter().collect();
        sections.extend(walker.build_sections(top.saturating_sub(1))?);
        Ok(sections)
    }
}
