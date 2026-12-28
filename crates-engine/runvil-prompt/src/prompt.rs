//! Holds the parsed prompt tree ([`Prompt`], [`Section`], [`Block`], [`BodyText`]),
//! [`PromptFinder`], and prompt parsing.
//!
//! Code outside the Engine reads a prompt's file, its frontmatter, and the
//! prompts its lists reach; the tree below them is the Engine's, reached
//! through [`crate::detail`].

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use runvil_lua::LuaProgram;
use runvil_types::{
    Error, ErrorCode, ErrorFact, ToolDescriptor, make_failure_error, place, with_fact,
};

use crate::frontmatter::{PROMPTS_KEY, SplitSource};
use crate::sections::{PromptBody, SectionWalker};
use crate::{Frontmatter, error, frontmatter};

/// Finds a prompt's source by its name, such as `research.md`. The name is
/// the prompt's identity in [`Prompt::file`] and in parse diagnostics.
pub trait PromptFinder: Send + Sync {
    /// The source of the prompt named `name`, or the error saying why it
    /// cannot be found or read.
    ///
    /// # Errors
    /// [`Prompt::parse`] returns a root lookup error unchanged. For a
    /// listed prompt, it adds the listing `prompts:` line when known
    /// and the finder left the location unset.
    fn find(&self, name: &str) -> Result<String, Error>;
}

/// Any `Fn(&str) -> Result<String, Error>` is a finder, so a test or a
/// caller with one prompt needs no type of its own.
impl<Func> PromptFinder for Func
where
    Func: Fn(&str) -> Result<String, Error> + Send + Sync,
{
    fn find(&self, name: &str) -> Result<String, Error> {
        self(name)
    }
}

/// A stretch of a prompt's text, read in place from the one shared copy.
#[derive(Clone)]
pub struct BodyText {
    text: Arc<str>,
    range: Range<usize>,
}

impl BodyText {
    /// The text this stretch covers.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text[self.range.clone()]
    }

    /// The shared copy this stretch reads from, and the bytes of it the
    /// stretch covers: what a holder keeps to read the text later without
    /// copying it.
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

/// One executable block inside a section: a compiled Lua fence or prose.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Block {
    /// An exact `lua` fence compiled at parse time.
    Lua(LuaProgram),
    /// Author prose: the pending Markdown accumulated since the nearest
    /// preceding heading, `lua` fence, or thematic break, or since the
    /// preamble's start (after any ignored leading H1 document title).
    ///
    /// The executor installs it as the following Lua block's lazy `prose`
    /// template.
    #[non_exhaustive]
    Prose {
        /// Captured Markdown, trimmed of leading and trailing whitespace.
        text: BodyText,
        /// The 1-based line of the prompt file that `text` starts on.
        line: NonZeroU32,
    },
}

/// One section of a prompt: a heading, ordered blocks, and children.
///
/// The preamble, the content before the body's first section heading (after
/// any ignored leading H1 document title), is a section too when it holds a
/// `lua` fence: it has an empty name, no children, and the top level.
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
    /// Returns the heading text (the section's address), with a space for
    /// each soft or hard line break. The preamble's name is empty.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the heading level (1 through 6).
    #[must_use]
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Returns the ordered Lua and prose blocks of this section.
    #[must_use]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Returns the child sections nested under this one.
    #[must_use]
    pub fn children(&self) -> &[Section] {
        &self.children
    }

    /// The section's own raw Markdown: from just after its heading to the next
    /// heading of any level, leading blank lines and trailing whitespace trimmed.
    #[must_use]
    pub fn markdown(&self) -> &str {
        self.markdown.as_str()
    }

    /// The section's own raw Markdown as a stretch of the shared prompt
    /// text, which a reader takes without copying it.
    #[must_use]
    pub fn markdown_text(&self) -> &BodyText {
        &self.markdown
    }

    /// The 1-based line of the prompt file that the section's own raw
    /// Markdown starts on.
    #[must_use]
    pub fn markdown_line(&self) -> NonZeroU32 {
        self.markdown_line
    }

    /// The prologue: the first block, when it is Lua.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn prologue(&self) -> Option<&LuaProgram> {
        match self.blocks.first() {
            Some(Block::Lua(program)) => Some(program),
            _ => None,
        }
    }

    /// Text of the last prose block, or `""` when the section has none.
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

    /// The epilog: the last block, when it is Lua and not the only block.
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

/// A fully parsed prompt file.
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
    /// Every other prompt the `prompts:` lists reach from this one, by the
    /// name it was found under. Only the prompt a parse returns holds any:
    /// the table of each prompt in it is empty.
    pub(crate) linked: BTreeMap<String, Arc<Prompt>>,
}

const SUPPORTED_MAJOR: u32 = 0;

impl Prompt {
    /// Checks the root and each linked prompt once, in filename order after the root.
    /// [`Self::parse`] alone permits inspection of other language versions.
    ///
    /// # Errors
    /// Returns `StructureInvalid` for a missing marker or `UnsupportedVersion`
    /// at the first incompatible `runvil:` declaration.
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

    /// Returns the name the prompt was found under: the `name` given to
    /// [`parse`](Prompt::parse), or the `prompts:` entry that listed it.
    /// A failure uses it as the file of its location.
    #[must_use]
    pub fn file(&self) -> &str {
        &self.file.name
    }

    /// Returns the exact UTF-8 text [`PromptFinder::find`] supplied for
    /// [`Self::file`], including the frontmatter, any byte order mark,
    /// original line endings and trailing whitespace.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.file.source
    }

    /// Returns the parsed frontmatter.
    #[must_use]
    pub fn frontmatter(&self) -> &Frontmatter {
        &self.frontmatter
    }

    /// Returns the unified [`ToolDescriptor`] describing this prompt as a
    /// callable tool.
    #[must_use]
    pub fn tool_info(&self) -> &Arc<ToolDescriptor> {
        self.frontmatter.tool_info()
    }

    /// Returns every other prompt the `prompts:` lists reach from this
    /// one, in the order of their names: the prompts this one lists, the
    /// prompts those list, and so on, each once and each already parsed.
    /// [`file`](Prompt::file) is the name a prompt was listed under.
    ///
    /// [`Prompt::parse`] stores all links on the root prompt. Calling
    /// `linked` on a prompt from this iterator yields an empty iterator.
    /// During a run, each caller can `execute` only the names in its own
    /// [`Frontmatter::prompts`] list.
    pub fn linked(&self) -> impl Iterator<Item = &Arc<Prompt>> {
        self.linked.values()
    }

    /// The entry-point section: the first top-level section in file order;
    /// the Engine reaches it through [`crate::detail::entry`].
    #[must_use]
    pub(crate) fn entry(&self) -> Option<&Section> {
        self.sections.first()
    }

    /// Finds the prompt `name` through `finder` and parses it, then finds
    /// and parses every prompt its `prompts:` list reaches. A find failure
    /// is the parse result. `name` names the prompt in failures and in
    /// [`Prompt::file`].
    ///
    /// A listed prompt is found under the name its entry gives, parsed as
    /// `name` is, and its own list is read in turn, so the returned prompt
    /// holds every prompt the lists reach, each once, as
    /// [`Prompt::linked`] gives them. An entry that names a prompt the
    /// parse has already reached, `name` included, finds nothing again, so
    /// prompts may list each other.
    ///
    /// # Errors
    /// Returns the finder's error for `name` unchanged. For a listed
    /// prompt, internal errors also pass through unchanged. For other
    /// finder errors, an existing location keeps its coordinates and
    /// takes the listing prompt's filename if its own is empty. An error
    /// without a location points to the listing prompt's `prompts:`
    /// line when one line declares that key. A
    /// listed prompt that fails to parse fails the parse with its own
    /// failure, located in the listed prompt. Otherwise returns an
    /// [`Error`] whose code is:
    ///
    /// - `FrontmatterInvalid` when the `---` delimiters are missing or the
    ///   frontmatter fails to decode or validate its
    ///   [`Frontmatter`] declarations.
    /// - `StructureInvalid` when a heading skips a level (such as an H4
    ///   directly under an H2, or a first heading deeper than a later
    ///   one), a second H1 heading follows a leading H1 document title, a
    ///   heading is empty, or two sibling sections have the same name.
    /// - `FenceInvalid` when a `lua` fence is left open, or anywhere in the
    ///   body a fence or line breaks the strict Lua fence rule.
    /// - `Substitution` when a prose block contains an invalid `{{...}}`
    ///   placeholder (unclosed, whitespace inside delimiters, empty segment,
    ///   bare `{{var}}` or `{{sys}}`, or recursive `{{prose}}`).
    /// - `LuaCompile` when a Lua block fails to compile as Lua.
    /// - `Internal` when the parser fails through no fault of the prompt:
    ///   one of its own invariants breaks, or the Lua compiler cannot start.
    pub fn parse(finder: &dyn PromptFinder, name: &str) -> Result<Prompt, Error> {
        let source = finder.find(name)?;
        let mut prompt = Self::parse_source(source, name)?;
        prompt.linked = Self::parse_linked(finder, &prompt)?;
        Ok(prompt)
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
