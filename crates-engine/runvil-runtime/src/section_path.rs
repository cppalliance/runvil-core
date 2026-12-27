//! Section positions and paths in a prompt: [`SectionPos`] with its
//! [`SlicePath`] and [`SectionIndex`], the forms a path takes, the one
//! lookup every function that names a section resolves through, and
//! walk-target resolution (where a control transfer lands, what a prompt
//! read sees, and the library a `require` loads).
//!
//! A section's Lua names another section by a path of titles. `name` is
//! the direct child with that title and `../name` is the sibling, both
//! counted from the path's origin, the section the path starts at. `/a/b`
//! starts at the top of the prompt and names one title per level, so it
//! names the same section from everywhere. The grammar of steps, escapes,
//! and trimming is `runvil_markdown::split`, which a path over parsed
//! text shares. A step is never empty, so no path names the preamble,
//! whose name is empty; a path can start at it, as at any section.
//!
//! Which forms a function takes is that function's rule, so the module
//! has one entry per rule: [`resolve_neighbor`] for the functions that run
//! a section, which take the two relative forms; [`find`] for the `prompt`
//! reads, which take all three; and [`resolve_from_top`] for `require`,
//! which takes only a path from the top. A well-formed path that names no
//! section is a miss, and its error says where the lookup looked and lists
//! the sections available at that level when any exist.

use std::fmt::Write as _;

use runvil_lua::{Library, LibraryBlock, LibraryKey, SectionRead, SectionText};
use runvil_markdown::{Steps, push_escaped_title, split};
use runvil_prompt::{Block, Prompt, Section, detail};
use runvil_types::Error;

use crate::{Result, error};

/// Where a sibling slice sits in the prompt tree: the index of each
/// ancestor section from the top level down to the slice's parent. The
/// empty path is the top-level slice. A chain names its walk position by
/// path so it borrows nothing from the tree the run shares through its
/// `Arc<Prompt>`; the path resolves to the slice on demand.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SlicePath(Vec<usize>);

impl SlicePath {
    /// The top-level slice.
    pub(crate) fn root() -> Self {
        Self::default()
    }

    /// The slice of `parent`'s children, where `parent` is the section at
    /// `index` of this slice.
    pub(crate) fn child(&self, index: SectionIndex) -> Self {
        let mut path = self.0.clone();
        path.push(index.0);
        Self(path)
    }

    /// Builds a slice path directly from its top-down ancestor indices.
    pub(crate) fn from_indices(indices: Vec<usize>) -> Self {
        Self(indices)
    }

    /// Each ancestor's index, from the top level down.
    pub(crate) fn indices(&self) -> &[usize] {
        &self.0
    }

    /// Resolves the path against `prompt`. A path the scheduler built is
    /// always in range; an out-of-range index resolves to the empty slice,
    /// which the walk treats as exhausted rather than panicking.
    pub(crate) fn resolve<'p>(&self, prompt: &'p Prompt) -> &'p [Section] {
        let mut slice = detail::sections(prompt);
        for &index in &self.0 {
            slice = slice.get(index).map_or(&[], Section::children);
        }
        slice
    }
}

/// A section's position in its sibling slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SectionIndex(usize);

impl SectionIndex {
    /// The slice's first section.
    pub(crate) const FIRST: SectionIndex = SectionIndex(0);

    /// The section at `index` in its slice.
    pub(crate) fn new(index: usize) -> SectionIndex {
        SectionIndex(index)
    }

    /// The position as a slice index.
    pub(crate) fn get(self) -> usize {
        self.0
    }

    /// The section after this one in the same slice.
    pub(crate) fn next(self) -> SectionIndex {
        SectionIndex(self.0 + 1)
    }
}

/// A section's place in the prompt tree: the path of its sibling slice and
/// its index in that slice. A position the walk moves to may sit past its
/// slice's last section, where it names no section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SectionPos {
    /// The path of the section's sibling slice.
    pub(crate) slice: SlicePath,
    /// The section's index in that slice.
    pub(crate) index: SectionIndex,
}

impl SectionPos {
    /// The top-level section at `index`.
    pub(crate) fn top(index: SectionIndex) -> SectionPos {
        SectionPos {
            slice: SlicePath::root(),
            index,
        }
    }

    /// The next sibling.
    #[cfg(test)]
    pub(crate) fn next(&self) -> SectionPos {
        SectionPos {
            slice: self.slice.clone(),
            index: self.index.next(),
        }
    }

    /// This section's child at `index`.
    pub(crate) fn child(&self, index: SectionIndex) -> SectionPos {
        SectionPos {
            slice: self.slice.child(self.index),
            index,
        }
    }

    /// The section's sibling slice, resolved against `prompt`.
    pub(crate) fn siblings<'p>(&self, prompt: &'p Prompt) -> &'p [Section] {
        self.slice.resolve(prompt)
    }

    /// The section, or `None` when the index is past its slice.
    pub(crate) fn section<'p>(&self, prompt: &'p Prompt) -> Option<&'p Section> {
        self.siblings(prompt).get(self.index.0)
    }

    /// The section's name, or the prompt's frontmatter `name` when the
    /// index is past its slice: a chain's section name before its first
    /// entry.
    pub(crate) fn name<'p>(&self, prompt: &'p Prompt) -> &'p str {
        self.section(prompt)
            .map_or(prompt.frontmatter().name(), Section::name)
    }
}

/// The direct child of the section at `origin` titled `title`.
fn child(origin: &SectionPos, prompt: &Prompt, title: &str) -> Option<SectionPos> {
    let children = origin.section(prompt)?.children();
    position(children, title, None).map(|index| origin.child(index))
}

/// The sibling of the section at `origin` titled `title`: another section
/// under the same parent, never the section itself.
fn sibling(origin: &SectionPos, prompt: &Prompt, title: &str) -> Option<SectionPos> {
    position(origin.siblings(prompt), title, Some(origin.index)).map(|index| SectionPos {
        slice: origin.slice.clone(),
        index,
    })
}

/// The index of the section titled `title` in `slice`, passing over the
/// section at `skip`. Sibling titles are unique, so there is at most one.
fn position(slice: &[Section], title: &str, skip: Option<SectionIndex>) -> Option<SectionIndex> {
    slice
        .iter()
        .enumerate()
        .map(|(index, section)| (SectionIndex::new(index), section))
        .find(|(index, section)| Some(*index) != skip && section.name() == title)
        .map(|(index, _)| index)
}

/// What a well-formed path named.
#[derive(Debug)]
pub(crate) enum Lookup {
    /// The section at this position.
    Found(SectionPos),
    /// No section. The error is the not-found error for the path.
    Missing(Error),
}

impl Lookup {
    /// The section's position, for a function that must reach one.
    ///
    /// # Errors
    /// Returns the not-found error of a miss.
    pub(crate) fn required(self) -> Result<SectionPos> {
        match self {
            Lookup::Found(pos) => Ok(pos),
            Lookup::Missing(error) => Err(error),
        }
    }
}

/// Resolves a path that names a neighbor of `origin`: `name` for a direct
/// child or `../name` for a sibling. These two forms are a section's
/// visible set, and they are all that `call`, `jump`, `tasks.spawn`, and
/// `tasks.fanout` take.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the path is malformed, starts with
/// `/`, is neither relative form, or names no section.
pub(crate) fn resolve_neighbor(
    given: &str,
    prompt: &Prompt,
    origin: &SectionPos,
) -> Result<SectionPos> {
    let (from_top, titles) = titles(given)?;
    if from_top {
        return Err(error::make_lua_runtime_error(format!(
            "section path \"{given}\" starts with \"/\"; only require, prompt.section, and \
             prompt.section_or take a path from the top"
        )));
    }
    neighbor(given, &titles, prompt, origin)?.required()
}

/// Looks up a path a `prompt` read takes: either relative form from
/// `origin`, or a path from the top, which names any section.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the path is malformed, or is
/// relative and neither relative form. A path that names no section is a
/// [`Lookup::Missing`], not an error, so the caller decides whether a miss
/// raises.
pub(crate) fn find(given: &str, prompt: &Prompt, origin: &SectionPos) -> Result<Lookup> {
    let (from_top, titles) = titles(given)?;
    if from_top {
        from_top_lookup(given, &titles, prompt)
    } else {
        neighbor(given, &titles, prompt, origin)
    }
}

/// Resolves a path from the top of the prompt, the only form `require`
/// takes. It names the same section wherever it is written.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the path is malformed, does not
/// start with `/`, or names no section.
pub(crate) fn resolve_from_top(given: &str, prompt: &Prompt) -> Result<SectionPos> {
    let (from_top, titles) = titles(given)?;
    if !from_top {
        return Err(error::make_lua_runtime_error(format!(
            "section path \"{given}\" does not start with \"/\"; require takes a path from the \
             top, such as \"/helpers\""
        )));
    }
    from_top_lookup(given, &titles, prompt)?.required()
}

/// The path from the top that names the section at `pos`, such as
/// `/Main/Kid`: how the Engine prints a section's address.
pub(crate) fn path_from_top(prompt: &Prompt, pos: &SectionPos) -> String {
    let mut path = String::new();
    let mut slice = detail::sections(prompt);
    for &index in pos.slice.indices().iter().chain([&pos.index.get()]) {
        let Some(section) = slice.get(index) else {
            break;
        };
        path.push('/');
        push_escaped_title(&mut path, section.name());
        slice = section.children();
    }
    path
}

/// Splits `given` into `(from_top, titles)`.
///
/// # Errors
/// Returns a `LuaRuntime` failure for a path the grammar refuses, and for
/// the two forms only a path over parsed text has: `//` and an index.
fn titles(given: &str) -> Result<(bool, Vec<String>)> {
    let Steps { from_top, steps } = split(given)
        // lint-allow(flattened-error): split returns a String message with no source chain
        .map_err(|message| error::make_lua_runtime_error(format!("section {message}")))?;
    if steps.iter().any(|step| step.deep) {
        return Err(error::make_lua_runtime_error(format!(
            "section path \"{given}\" has an empty step"
        )));
    }
    if steps.iter().any(|step| step.index.is_some()) {
        return Err(error::make_lua_runtime_error(format!(
            "section path \"{given}\" has an index; a path in a prompt takes none"
        )));
    }
    Ok((from_top, steps.into_iter().map(|step| step.title).collect()))
}

/// What a lookup wanted of the section it searched.
#[derive(Clone, Copy)]
enum Wanted {
    /// A direct child with the title.
    Child,
    /// A sibling with the title.
    Sibling,
}

/// Looks up the relative path whose titles are `titles` from `origin`.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the titles are neither `name` nor
/// `..` and a name.
fn neighbor(
    given: &str,
    titles: &[String],
    prompt: &Prompt,
    origin: &SectionPos,
) -> Result<Lookup> {
    let (wanted, title) = match titles {
        [name] if name == ".." => {
            return Err(error::make_lua_runtime_error(format!(
                "section path \"{given}\" needs a name after \"..\""
            )));
        }
        [name] => (Wanted::Child, name),
        [parent, name] if parent == ".." && name != ".." => (Wanted::Sibling, name),
        _ => {
            return Err(error::make_lua_runtime_error(format!(
                "section path \"{given}\" has more than one name; a relative path is a child's \
                 name, or \"../\" and a sibling's name"
            )));
        }
    };
    let found = match wanted {
        Wanted::Child => child(origin, prompt, title),
        Wanted::Sibling => sibling(origin, prompt, title),
    };
    Ok(match found {
        Some(pos) => Lookup::Found(pos),
        None => Lookup::Missing(make_not_found_error(
            given,
            prompt,
            Some(origin),
            wanted,
            title,
        )),
    })
}

/// Looks up the path from the top whose titles are `titles`: one child
/// per step, starting from the top-level sections.
///
/// # Errors
/// Returns a `LuaRuntime` failure when a title is `..`, and an `Internal`
/// failure for a path with no step.
fn from_top_lookup(given: &str, titles: &[String], prompt: &Prompt) -> Result<Lookup> {
    if titles.iter().any(|title| title == "..") {
        return Err(error::make_lua_runtime_error(format!(
            "section path \"{given}\" uses \"..\"; a path from the top takes none"
        )));
    }
    let mut reached: Option<SectionPos> = None;
    for title in titles {
        let found = match &reached {
            None => position(detail::sections(prompt), title, None).map(SectionPos::top),
            Some(parent) => child(parent, prompt, title),
        };
        let Some(pos) = found else {
            // The walk stopped where it had reached, which has no such
            // section below it.
            let error = make_not_found_error(given, prompt, reached.as_ref(), Wanted::Child, title);
            return Ok(Lookup::Missing(error));
        };
        reached = Some(pos);
    }
    reached
        .map(Lookup::Found)
        .ok_or_else(|| error::make_internal_error("a section path has no step"))
}

/// The error for a path that names no section: the path as it was given,
/// the section that was searched, or `None` for the top level, what was
/// wanted there, and the sections available at that level when any exist.
/// The preamble is named in words, because its address, the path of an
/// empty name, would read as the top level.
fn make_not_found_error(
    given: &str,
    prompt: &Prompt,
    searched: Option<&SectionPos>,
    wanted: Wanted,
    title: &str,
) -> Error {
    let looked = match searched {
        None => format!("the top level has no section `{title}`"),
        Some(pos) => {
            let preamble = pos
                .section(prompt)
                .is_some_and(|section| section.name().is_empty());
            let searched = if preamble {
                "the preamble".to_owned()
            } else {
                format!("`{}`", path_from_top(prompt, pos))
            };
            let wanted = match wanted {
                Wanted::Child => "child",
                Wanted::Sibling => "sibling",
            };
            format!("{searched} has no {wanted} `{title}`")
        }
    };
    let mut message = format!("section `{}` not found: {looked}", given.trim());
    let mut available = available_sections(prompt, searched, wanted);
    if let Some(first) = available.next() {
        let _ = write!(&mut message, "; available: `{first}`");
        for name in available {
            let _ = write!(&mut message, ", `{name}`");
        }
    }
    error::make_lua_runtime_error(message)
}

/// The named sections available at the searched level, in prompt order,
/// omitting the preamble (empty name) and, for sibling lookups, the
/// section itself.
fn available_sections<'a>(
    prompt: &'a Prompt,
    searched: Option<&SectionPos>,
    wanted: Wanted,
) -> impl Iterator<Item = &'a str> {
    let (slice, skip): (&[Section], Option<SectionIndex>) = match searched {
        None => (detail::sections(prompt), None),
        Some(pos) => match wanted {
            Wanted::Child => (pos.section(prompt).map_or(&[][..], Section::children), None),
            Wanted::Sibling => (pos.siblings(prompt), Some(pos.index)),
        },
    };
    slice
        .iter()
        .enumerate()
        .filter(move |(index, section)| {
            Some(SectionIndex::new(*index)) != skip && !section.name().is_empty()
        })
        .map(|(_, section)| section.name())
}

/// What a prompt read sees of the section `path` names: its own raw
/// Markdown, read in place from the shared prompt text, with the file line
/// it starts on, or the not-found error when
/// the path names no section. A relative path starts at the library `from`
/// names, when a library's code made the read, and otherwise at `origin`,
/// the section that is running.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the path is malformed (see
/// [`find`]), and an `Internal` failure for a key that names
/// no section position.
pub(crate) fn read_section(
    path: &str,
    prompt: &Prompt,
    origin: &SectionPos,
    from: Option<&LibraryKey>,
) -> Result<SectionRead> {
    let library = from.map(library_position).transpose()?;
    let origin = library.as_ref().unwrap_or(origin);
    let pos = match find(path, prompt, origin)? {
        Lookup::Found(pos) => pos,
        Lookup::Missing(error) => return Ok(SectionRead::Missing(error)),
    };
    let section = pos
        .section(prompt)
        .ok_or_else(|| error::make_internal_error("a resolved section path names no section"))?;
    let (text, range) = section.markdown_text().shared();
    Ok(SectionRead::Found(SectionText::new(
        text,
        range,
        section.markdown_line(),
    )))
}

/// Where a jump, a `call`, or a spawn lands: the target's position, and
/// whether reaching it descends into the caller's child slice.
#[derive(Debug)]
pub(crate) struct JumpTarget {
    /// The target's position.
    pub(crate) pos: SectionPos,
    /// Whether the target is a direct child of the caller, so a jump
    /// to it starts a child-level walk.
    pub(crate) descends: bool,
}

/// Resolves the relative `path` and classifies the target: a direct child
/// of the caller starts a child-level walk, and a sibling is a
/// section of the caller's own slice.
///
/// The path starts at the library `from` names, when a library's code
/// made the request, and otherwise at `origin`, the section that is
/// running.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the path is malformed, is not one
/// of the two relative forms, or names no section (see
/// [`resolve_neighbor`]), and an `Internal` failure for a
/// key that names no section position.
pub(crate) fn resolve_jump_target(
    path: &str,
    prompt: &Prompt,
    origin: &SectionPos,
    from: Option<&LibraryKey>,
) -> Result<JumpTarget> {
    let library = from.map(library_position).transpose()?;
    let origin = library.as_ref().unwrap_or(origin);
    let pos = resolve_neighbor(path, prompt, origin)?;
    let descends = origin.slice != pos.slice;
    Ok(JumpTarget { pos, descends })
}

/// The key naming the section at `pos`: every index along its path, then
/// its own, dot-joined, so each position has its own.
fn library_key(pos: &SectionPos) -> LibraryKey {
    let mut key = String::new();
    for ancestor in pos.slice.indices() {
        let _ = write!(&mut key, "{ancestor}.");
    }
    let _ = write!(&mut key, "{}", pos.index.get());
    LibraryKey::new(key)
}

/// The position of the library section `key` names: where a relative path
/// in that library's code starts.
///
/// # Errors
/// Returns an `Internal` failure when `key` is not one [`library_key`]
/// built.
pub(crate) fn library_position(key: &LibraryKey) -> Result<SectionPos> {
    let mut indices = key
        .identity()
        .split('.')
        .map(str::parse)
        .collect::<std::result::Result<Vec<usize>, _>>()
        .map_err(|cause| {
            error::make_internal_error("a library key names no section position").with_cause(&cause)
        })?;
    let index = indices
        .pop()
        .ok_or_else(|| error::make_internal_error("a library key names no section position"))?;
    Ok(SectionPos {
        slice: SlicePath::from_indices(indices),
        index: SectionIndex::new(index),
    })
}

/// Resolves `path` for a `require` to its stable library identity and
/// canonical path from the top, without building or cloning its blocks.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the path is malformed, does not
/// start with `/`, or names no section.
pub(crate) fn resolve_library_key(prompt: &Prompt, path: &str) -> Result<(LibraryKey, String)> {
    let pos = resolve_from_top(path, prompt)?;
    Ok((library_key(&pos), path_from_top(prompt, &pos)))
}

/// Loads the library named by `key` on a `require` cache miss.
///
/// # Errors
/// Returns an `Internal` failure when `key` names no section position or
/// holds a block kind the Engine cannot run.
pub(crate) fn load_library(prompt: &Prompt, key: &LibraryKey) -> Result<Library> {
    let pos = library_position(key)?;
    let section = pos
        .section(prompt)
        .ok_or_else(|| error::make_internal_error("a resolved section path names no section"))?;
    build_library(section, key.clone(), path_from_top(prompt, &pos))
}

/// The library `section` makes under `key`, reported by `path`: each Lua
/// block in order, paired with the prose block right before it and the
/// line that prose starts on, or with an empty template and no line when
/// no prose block comes right before it. Prose after the last Lua block
/// pairs with nothing.
///
/// # Errors
/// Returns an `Internal` failure for a block kind the Engine cannot run.
fn build_library(section: &Section, key: LibraryKey, path: String) -> Result<Library> {
    let mut blocks = Vec::with_capacity(section.blocks().len());
    let mut pending = None;
    for block in section.blocks() {
        match block {
            Block::Prose { text, line, .. } => pending = Some((text.as_str(), *line)),
            Block::Lua(program) => {
                let (prose, line) = pending.take().unzip();
                blocks.push(LibraryBlock {
                    program: program.clone(),
                    prose: prose.unwrap_or_default().to_owned(),
                    line,
                });
            }
            // `Block` is `#[non_exhaustive]` across the crate seam; an
            // unlisted variant has no library form.
            _ => {
                return Err(error::make_internal_error(
                    "an unrecognized block kind cannot load",
                ));
            }
        }
    }
    Ok(Library { key, path, blocks })
}

#[cfg(test)]
#[path = "section_path-tests.rs"]
mod tests;
