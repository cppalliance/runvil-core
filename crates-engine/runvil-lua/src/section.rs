//! What the VM exchanges with its caller about sections: a block's result, a
//! `call` or `jump` target, the text a prompt read sees, and the library
//! sections `require` loads.

use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use mlua::{MultiValue, Value};
use runvil_types::Error;

use crate::error::{Result, make_lua_runtime_error, utf8_text};
use crate::program::is_ran_off;

/// How a Lua block ended, when it did not fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LuaBlockResult {
    /// The block ran off its end without executing a `return`: the
    /// section's next block runs.
    RanOff,
    /// The block executed a `return` at its top level, which ends the
    /// chain the block runs in: the first returned value as text, or
    /// `None` when that value is nil or the `return` gave no value.
    Returned(Option<String>),
    /// `jump` transferred control to the section this path names, called
    /// on this prompt line, which is `None` when the call found no author
    /// frame running.
    Jump(String, Option<NonZeroU32>),
}

/// Classifies what a prompt block called with the ran-off marker returned:
/// the marker as its first value means the block ran off its end, and
/// anything else is what a `return` the block executed gave, converted as
/// [`scalar_return`] converts it.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the block returned a first value
/// that is not a supported scalar.
pub(crate) fn block_result(returned: MultiValue) -> Result<LuaBlockResult> {
    if returned.iter().next().is_some_and(is_ran_off) {
        return Ok(LuaBlockResult::RanOff);
    }
    scalar_return(returned).map(LuaBlockResult::Returned)
}

/// Renders a returned Lua scalar as the section's result string. Tables and other
/// non-scalar returns are errors.
fn value_to_string(value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.to_string_lossy()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Boolean(b) => Ok(b.to_string()),
        other => Err(make_lua_runtime_error(format!(
            "cannot return a {} as a result",
            other.type_name()
        ))),
    }
}

/// Converts only the first returned Lua value into an optional scalar string.
///
/// Later values are ignored. A missing or nil first value returns `None`.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the first value is not a supported
/// scalar.
pub(crate) fn scalar_return(returned: MultiValue) -> Result<Option<String>> {
    match returned.into_iter().next() {
        None | Some(Value::Nil) => Ok(None),
        Some(value) => value_to_string(&value).map(Some),
    }
}

/// Reads a `call` / `jump` target: a section path, as the author wrote it.
///
/// # Errors
/// Returns a Lua error when the value is not a string, or is a string
/// that is not UTF-8.
pub(crate) fn resolve_section_target(value: Value) -> mlua::Result<String> {
    match value {
        Value::String(s) => Ok(utf8_text(&s, "section target")?.to_owned()),
        other => Err(mlua::Error::external(format!(
            "section target must be a string, got {}",
            other.type_name()
        ))),
    }
}

/// What a prompt read sees of one section: its own raw Markdown, read in
/// place from the prompt text the run shares, so a read copies only what
/// it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionText {
    /// The text the Markdown is a stretch of.
    text: Arc<str>,
    /// The bytes of `text` the Markdown covers.
    range: Range<usize>,
    /// The line of the prompt file the Markdown starts on.
    line: NonZeroU32,
}

impl SectionText {
    /// A section's Markdown: the bytes `range` of `text`, which start on
    /// `line` of the prompt file.
    #[must_use]
    pub fn new(text: Arc<str>, range: Range<usize>, line: NonZeroU32) -> Self {
        Self { text, range, line }
    }

    /// The section's own raw Markdown. A range that does not lie in the
    /// text reads as empty.
    #[must_use]
    pub fn markdown(&self) -> &str {
        self.text.get(self.range.clone()).unwrap_or_default()
    }

    /// The line of the prompt file the Markdown starts on.
    #[must_use]
    pub fn line(&self) -> NonZeroU32 {
        self.line
    }
}

/// What a prompt read found for a well-formed path.
#[derive(Debug, Clone)]
pub enum SectionRead {
    /// The section the path names.
    Found(SectionText),
    /// No section. The error says where the lookup looked:
    /// `prompt.section` raises it, and `prompt.section_or` returns nil in
    /// its place.
    Missing(Error),
}

/// Which library a `require` resolved to, opaque to this crate.
///
/// The caller encodes a library section's position in the identity
/// string; `require`'s cache keys on that identity, never on the path's
/// text, so a library loads once however its path is spaced.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LibraryKey(String);

impl LibraryKey {
    /// Builds a key whose stable identity is `identity`.
    #[must_use]
    pub fn new(identity: String) -> Self {
        Self(identity)
    }

    /// Returns the identity the key was built from.
    #[must_use]
    pub fn identity(&self) -> &str {
        &self.0
    }

    /// Consumes the key and returns its owned identity string.
    #[must_use]
    pub(crate) fn into_identity(self) -> String {
        self.0
    }
}

/// What `require` loads from one library section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    /// Which library this is: the cache key.
    pub key: LibraryKey,
    /// The library section's path from the top of the prompt, such as
    /// `/helpers`, which its load reports and a cycle error name.
    pub path: String,
    /// The section's blocks in order.
    pub blocks: Vec<LibraryBlock>,
}

/// One block of a library section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryBlock {
    /// The block's compiled Lua.
    pub program: crate::LuaProgram,
    /// The block's prose template, the Markdown before it.
    pub prose: String,
    /// The prompt line the prose template starts on, which its render
    /// receives; `None` when no prose comes right before the block.
    pub line: Option<NonZeroU32>,
}
