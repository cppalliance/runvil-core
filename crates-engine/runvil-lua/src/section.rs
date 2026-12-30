//! Value types the VM exchanges with its caller about prompt sections: how a
//! block finished ([`LuaBlockResult`]), what a `prompt.section` or
//! `prompt.section_or` read saw ([`SectionRead`] and [`SectionText`]), and
//! which library sections `require` caches and loads ([`LibraryKey`],
//! [`Library`], and [`LibraryBlock`]).
//!
//! Reach for these types when implementing the section-read callback for
//! [`SectionVm::install_control_globals`](crate::SectionVm::install_control_globals),
//! implementing the resolver and loader callbacks for
//! [`SectionVm::install_require`](crate::SectionVm::install_require), or
//! handling [`CoroStep::Done`](crate::CoroStep::Done) after stepping a block
//! coroutine. All six types are re-exported at the crate root.
//!
//! Pick a different module for everything around these values:
//! - [`SectionVm`](crate::SectionVm) and [`CoroStep`](crate::CoroStep) for
//!   driving coroutine execution and installing callbacks.
//! - [`Request`](crate::Request) and [`Answer`](crate::Answer) for suspending
//!   yields such as `call`, `tasks.spawn`, tool calls, and model calls.
//! - [`LuaProgram`](crate::LuaProgram) for compiling and loading Lua chunks.
//!
//! ## Automatic behavior vs caller duties
//!
//! - This crate validates `jump`, `prompt`, and `require` path arguments as
//!   UTF-8 strings, keys `require`'s per-VM cache on [`LibraryKey::identity`],
//!   swaps each [`LibraryBlock::prose`] in and restores the caller's previous
//!   `prose` read on exit, and reports [`Library::path`] to the emitter for
//!   load start, success, and failure.
//! - This crate does not parse prompt structure or resolve section paths. The
//!   caller assigns opaque [`LibraryKey`] identities, resolves paths relative
//!   to the running section (or the `from` library when provided), returns
//!   [`SectionRead::Missing`] for well-formed paths that name no section
//!   (reserving `Err` for malformed paths or internal failures), and maps
//!   [`LuaBlockResult::Jump`] targets to the next section to run.

use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use mlua::{MultiValue, Value};
use runvil_types::Error;

use crate::error::{Result, make_lua_runtime_error, utf8_text};
use crate::program::is_ran_off;

/// How a Lua prompt block finished when it did not exit with an error (or
/// when a recorded `jump` took precedence over a later error).
///
/// Returned inside [`CoroStep::Done`](crate::CoroStep::Done) once a block's
/// coroutine exits. A recorded `jump` wins even if `pcall` catches its
/// unwinding error and the block later raises, because the VM drains the jump
/// slot before matching `Ok` versus `Err`. The VM does not advance blocks or
/// move between sections on its own; the caller inspects this value to decide
/// whether to run the next block in the section, finish the chain, or transfer
/// control to another section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LuaBlockResult {
    /// The block reached its end without executing a top-level `return` or
    /// `jump`.
    ///
    /// Produced when the VM's internal ran-off marker is the block's first
    /// return value. The caller normally advances to the section's next block.
    RanOff,
    /// The block executed a top-level `return`, ending the chain it runs in.
    ///
    /// Carries the first returned value converted to text, or `None` for a
    /// bare `return` or `return nil`. Any additional returned values are
    /// ignored. Strings convert with lossy UTF-8 decoding; integers, numbers,
    /// and booleans use their display formatting; non-scalar values such as
    /// tables, functions, userdata, and threads fail the block with a
    /// `LuaRuntime` error.
    Returned(Option<String>),
    /// The block called `jump` to transfer control to another section.
    ///
    /// The first field is the UTF-8 path string exactly as passed to `jump`
    /// (not trimmed or resolved by this crate). The second field is the
    /// 1-based prompt line of the innermost running prompt-block frame when
    /// `jump` was called, or `None` when no prompt-block frame was on the Lua
    /// stack. `jump` records its target and raises an unwinding error; if
    /// `pcall` catches that error, a later `jump` before exit overwrites the
    /// earlier target, and the recorded `jump` still wins even if the block
    /// later raises because the VM drains the jump slot before matching `Ok`
    /// versus `Err`. `jump` is refused inside adhoc tool handlers and while a
    /// `require` library is loading, so those calls fail before producing this
    /// variant.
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
    scalar_return(returned.into_iter().next()).map(LuaBlockResult::Returned)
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

/// Converts one Lua result to text. A missing or nil value returns `None`.
///
/// # Errors
/// Returns a `LuaRuntime` failure when the first value is not a supported
/// scalar.
pub(crate) fn scalar_return(first: Option<Value>) -> Result<Option<String>> {
    match first {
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

/// A zero-copy slice of one section's raw Markdown inside shared prompt text.
///
/// Returned inside [`SectionRead::Found`] by the caller's read callback for
/// `prompt.section` and `prompt.section_or`. Sharing the backing `Arc<str>`
/// avoids copying the full prompt or the section body until a Lua call reads
/// it.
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
    /// Creates a view over `range` within `text`, starting at the 1-based
    /// prompt line `line`.
    ///
    /// Pass the byte range of the section's own raw Markdown and the line it
    /// begins on so `prompt.section` and `prompt.section_or` can report
    /// accurate line numbers when matching selectors. This constructor does
    /// not validate `range` against `text`; an invalid range reads as empty
    /// from [`Self::markdown`].
    #[must_use]
    pub fn new(text: Arc<str>, range: Range<usize>, line: NonZeroU32) -> Self {
        Self { text, range, line }
    }

    /// Returns the section's raw Markdown substring.
    ///
    /// Returns `""` if the stored byte range is out of bounds, reversed, or
    /// does not fall on UTF-8 character boundaries in the backing text.
    #[must_use]
    pub fn markdown(&self) -> &str {
        self.text.get(self.range.clone()).unwrap_or_default()
    }

    /// Returns the 1-based prompt line where this section's Markdown starts.
    #[must_use]
    pub fn line(&self) -> NonZeroU32 {
        self.line
    }
}

/// Outcome of a section lookup for a well-formed path.
///
/// Returned by the `read` callback passed to
/// [`SectionVm::install_control_globals`](crate::SectionVm::install_control_globals).
/// Use [`Self::Missing`] rather than `Err(...)` when the path is valid but
/// names no section: `prompt.section_or` turns [`Self::Missing`] into Lua
/// `nil`, whereas both `prompt.section` and `prompt.section_or` raise an
/// `Err(...)` returned directly by the callback.
#[derive(Debug, Clone)]
pub enum SectionRead {
    /// The path resolved to a section, carrying its raw Markdown and starting
    /// line.
    Found(SectionText),
    /// The path is well-formed but names no section.
    ///
    /// `prompt.section` raises the carried error; `prompt.section_or` ignores
    /// it and returns Lua `nil`.
    Missing(Error),
}

/// Opaque, caller-assigned identity for a library section loaded by `require`.
///
/// The caller encodes the section's canonical position (for example,
/// dot-joined section indices) into the identity string. This crate never
/// parses the string. `require`'s per-VM cache keys strictly on
/// [`Self::identity`] equality rather than the raw path text, so differently
/// spaced paths that resolve to the same key load the library once. Inside
/// the library's environment, this identity resolves relative paths from the
/// library's own section through two distinct channels: the suspending yield
/// shims (`call`, `tasks.spawn`, and `tasks.fanout`) attach it as `from`
/// (`Option<LibraryKey>`) on [`Request::Call`](crate::Request::Call) and
/// [`Request::Spawn`](crate::Request::Spawn), whereas `prompt.section` and
/// `prompt.section_or` pass it as `Option<LibraryKey>` to the `read` callback
/// installed by
/// [`SectionVm::install_control_globals`](crate::SectionVm::install_control_globals).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LibraryKey(String);

impl LibraryKey {
    /// Wraps an opaque `identity` string as a library key.
    ///
    /// Pick a canonical string that uniquely identifies one section across
    /// every valid spelling of its path, because `require` caches loaded
    /// results by exact string match.
    #[must_use]
    pub fn new(identity: String) -> Self {
        Self(identity)
    }

    /// Returns the opaque identity string stored in this key.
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

/// Compiled blocks and metadata that `require` loads for one library section.
///
/// Returned by the `loader` callback passed to
/// [`SectionVm::install_require`](crate::SectionVm::install_require) on a
/// cache miss. `require` runs [`Self::blocks`] in order inside the calling
/// block's coroutine: a block that runs off its end advances to the next, the
/// first block that executes a `return` ends the load with that value (or
/// `true` for `nil` or no value), and running off every block (including an
/// empty `blocks` list) returns `true`. If a load fails or is canceled before
/// finishing, its in-progress cache marker is removed so a later `require`
/// retries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    /// Cache key identifying this library section.
    ///
    /// Also used as the origin for relative paths inside the library: the
    /// `call`, `tasks.spawn`, and `tasks.fanout` yield shims attach it as
    /// `from` (`Option<LibraryKey>`) on
    /// [`Request::Call`](crate::Request::Call) and
    /// [`Request::Spawn`](crate::Request::Spawn), while `prompt.section` and
    /// `prompt.section_or` pass it as `Option<LibraryKey>` to the `read`
    /// callback installed by
    /// [`SectionVm::install_control_globals`](crate::SectionVm::install_control_globals).
    pub key: LibraryKey,
    /// The library section's canonical path from the top of the prompt, such
    /// as `/helpers`, reported to the emitter for load start, success, and
    /// failure.
    ///
    /// Cycle error messages instead use the path string returned alongside
    /// [`LibraryKey`] by the resolver callback.
    pub path: String,
    /// The library section's Lua blocks in execution order.
    pub blocks: Vec<LibraryBlock>,
}

/// One compiled Lua block within a [`Library`] and the prose right before it.
///
/// Before any block executes during `require`, the VM prepares every block by
/// loading [`Self::program`] into the library's environment, so a load failure
/// aborts the whole load and emits `LibraryLoad::Failed` before block 1 runs.
/// While each block then executes, the VM replaces the `prose` slot with a lazy
/// render of [`Self::prose`] anchored at [`Self::line`] and restores the
/// caller's previous `prose` read on every exit (including errors and
/// cancellation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryBlock {
    /// The block's compiled Lua program, loaded into the library's environment
    /// and retained on the VM for error mapping if not already present.
    pub program: crate::LuaProgram,
    /// The raw prose template immediately preceding this block, or empty when
    /// no prose precedes it.
    ///
    /// Rendered lazily through the `render` callback given to
    /// [`SectionVm::install_require`](crate::SectionVm::install_require) on
    /// the block's first read of `prose`. Once both rendering and Lua string
    /// creation succeed, the result is memoized for later reads in the same
    /// block; the VM retries only if a prior read failed.
    pub prose: String,
    /// The 1-based prompt line where [`Self::prose`] starts, passed to the
    /// render callback given to
    /// [`SectionVm::install_require`](crate::SectionVm::install_require).
    ///
    /// `None` when no prose immediately precedes this block.
    pub line: Option<NonZeroU32>,
}
