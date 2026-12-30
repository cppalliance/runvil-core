//! Compiled Lua 5.5 programs and chunk-line to prompt-line diagnostic mapping.
//!
//! Reach for [`LuaProgram`] when you need to compile a prompt block or an
//! embedded Engine Lua chunk once in memory and load it into one or more
//! process-local [`mlua::Lua`] VMs without executing it at compile time.
//! Compiled programs retain their original source for diagnostics. Prompt
//! blocks keep chunk-relative Lua positions aligned with prompt-source line
//! numbers, while embedded chunks use line 1 and `@`-prefixed file paths.
//!
//! Pick a different module for other stages of the lifecycle: `runvil-prompt`
//! parses prompt files and compiles their `lua` fences into [`LuaProgram`]
//! values for you (reach for [`LuaProgram::compile`] directly only when
//! compiling standalone blocks outside `Prompt::parse`). Use
//! [`SectionVm::start_block_coro`](crate::SectionVm::start_block_coro) to
//! execute a compiled prompt block inside a sandboxed VM with cancellation,
//! coroutine yielding, and runtime error mapping.

use std::ffi::c_void;
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::sync::Arc;

use mlua::{Function, LightUserData, Lua, LuaOptions, StdLib, Value};
use runvil_types::{Error, ErrorCode};

use crate::error::{
    self, Result, authored_at, failure_text, lua_text, make_lua_compile_error,
    make_lua_runtime_error, root_text,
};

/// The text Lua writes in front of a string chunk's name where it gives a
/// position in that chunk, as in `[string "line 7"]:2:`.
pub(crate) const STRING_CHUNK_OPENING: &str = "[string \"";

/// The start of a prompt block's chunk name, `line N`, where `N` is the
/// prompt line the block starts on.
pub(crate) const PROMPT_CHUNK_PREFIX: &str = "line ";

/// What the name of every chunk of the Engine's own Lua starts with where
/// Lua gives a position in it: the directory the chunks are in.
pub(crate) const ENGINE_CHUNK_OPENING: &str = "crates-engine/runvil-lua/src/";

/// What Lua writes in front of a failure it raises in a chunk that was
/// compiled with no debug info.
const UNKNOWN_POSITION: &[u8] = b"?:?: ";

/// How many bytes at the start of `text`, a failure as Lua raised it, are
/// the position of a chunk of the Engine's own: `?:?: ` for a chunk with
/// no debug info, and [`ENGINE_CHUNK_OPENING`], a file name, a line, and
/// `: ` for any other. Zero for a text that starts with neither.
pub(crate) fn engine_position_len(text: &[u8]) -> usize {
    if text.starts_with(UNKNOWN_POSITION) {
        return UNKNOWN_POSITION.len();
    }
    let Some(rest) = text.strip_prefix(ENGINE_CHUNK_OPENING.as_bytes()) else {
        return 0;
    };
    let name = rest
        .iter()
        .take_while(|byte| !matches!(byte, b':' | b'/' | b'\n'))
        .count();
    let line = rest[name..].strip_prefix(b":").map_or(0, |after| {
        after
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    });
    if name == 0 || line == 0 || !rest[name + 1 + line..].starts_with(b": ") {
        return 0;
    }
    ENGINE_CHUNK_OPENING.len() + name + 1 + line + 2
}

/// `text` without the position [`engine_position_len`] finds at its
/// start.
pub(crate) fn without_engine_position(text: &str) -> &str {
    &text[engine_position_len(text.as_bytes())..]
}

/// The prompt-source line a compiler `diagnostic` names, for the chunk
/// named `chunk_name` that starts on `source_line`: the chunk-relative
/// line after the chunk's marker, mapped to its absolute line, or
/// `source_line` when the diagnostic names none or the mapping overflows.
pub(crate) fn compile_line(
    chunk_name: &str,
    source_line: NonZeroU32,
    diagnostic: &str,
) -> NonZeroU32 {
    let marker = format!("{STRING_CHUNK_OPENING}{chunk_name}\"]:");
    diagnostic
        .find(&marker)
        .map(|at| &diagnostic[at + marker.len()..])
        .and_then(|rest| {
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            absolute_line(source_line, rest[..digits].parse().ok()?)
        })
        .and_then(NonZeroU32::new)
        .unwrap_or(source_line)
}

/// The prompt line of line `chunk_line` of the chunk named `chunk_name`,
/// when that is a prompt block's name, `line N`: the block's line `N`
/// mapped as [`absolute_line`] maps it. `None` for any other name, or when
/// the line overflows `u32`.
pub(crate) fn prompt_line(chunk_name: &str, chunk_line: u32) -> Option<NonZeroU32> {
    let start = chunk_name.strip_prefix(PROMPT_CHUNK_PREFIX)?;
    if !start.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    absolute_line(start.parse().ok()?, chunk_line).and_then(NonZeroU32::new)
}

/// The prompt line of the first position in `text` that Lua writes for a
/// prompt block's line, `[string "line N"]:M:`, as a traceback names its
/// innermost author frame. The `<[string "line N"]:K>` that names where a
/// function is defined has no colon after its line and is skipped.
pub(crate) fn first_prompt_line(text: &str) -> Option<NonZeroU32> {
    text.match_indices(STRING_CHUNK_OPENING)
        .find_map(|(at, _)| {
            let (chunk_name, rest) = text[at + STRING_CHUNK_OPENING.len()..].split_once("\"]:")?;
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if !rest[digits..].starts_with(':') {
                return None;
            }
            prompt_line(chunk_name, rest[..digits].parse().ok()?)
        })
}

/// Rewrites chunk-relative line numbers for the named chunks in `owners`,
/// each a chunk name, the display location it maps to, and the
/// prompt-source line its chunk starts at, to absolute prompt-source lines,
/// and returns the rewritten message beside the first line it rewrote.
pub(crate) fn map_chunk_line_to_absolute(
    message: &str,
    owners: &[(&str, &str, NonZeroU32)],
) -> (String, Option<NonZeroU32>) {
    let markers: Vec<(String, &str, NonZeroU32)> = owners
        .iter()
        .filter(|(chunk_name, location, _)| !chunk_name.is_empty() && !location.is_empty())
        .map(|&(chunk_name, location, source_line)| {
            (
                format!("{STRING_CHUNK_OPENING}{chunk_name}\"]:"),
                location,
                source_line,
            )
        })
        .collect();
    let mut result = String::with_capacity(message.len() + 64);
    let mut rest = message;
    let mut tag: Option<(&str, u32)> = None;
    while let Some(start) = rest.find(STRING_CHUNK_OPENING) {
        result.push_str(&rest[..start]);
        let at = &rest[start..];
        let Some((marker, location, source_line)) = markers
            .iter()
            .find(|(marker, ..)| at.starts_with(marker.as_str()))
        else {
            result.push_str(STRING_CHUNK_OPENING);
            rest = &at[STRING_CHUNK_OPENING.len()..];
            continue;
        };
        let after = &at[marker.len()..];
        let digit_end = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        let has_trailing_colon = digit_end > 0 && after[digit_end..].starts_with(':');
        let absolute = after[..digit_end]
            .parse()
            .ok()
            .and_then(|chunk_line| absolute_line(*source_line, chunk_line));
        if let Some(absolute) = absolute {
            if has_trailing_colon {
                tag.get_or_insert((location, absolute));
            }
            let _ = write!(&mut result, "{location}:{absolute}");
            rest = &after[digit_end..];
        } else {
            result.push_str(marker);
            rest = after;
        }
    }
    result.push_str(rest);

    if let Some((location, absolute)) = tag {
        (
            format!("{location}:{absolute}: {result}"),
            NonZeroU32::new(absolute),
        )
    } else {
        (result, None)
    }
}

/// The absolute prompt-source line of `chunk_line`, a chunk-relative line,
/// in a chunk starting at `source_line`: the two summed, less one.
fn absolute_line(source_line: NonZeroU32, chunk_line: u32) -> Option<u32> {
    // Subtract from the nonzero start first so the last line fits even
    // at u32::MAX and chunk line zero still denotes the preceding line.
    source_line.get().checked_sub(1)?.checked_add(chunk_line)
}

/// A local name absent even as a substring of `source`. Outgrow the longest
/// matching suffix in one scan, so a long run of underscores stays cheap.
fn marker_name(source: &str) -> String {
    const BASE: &str = "__runvil_ran_off";
    let extra = source
        .match_indices(BASE)
        .map(|(at, _)| {
            let rest = &source[at + BASE.len()..];
            rest.len() - rest.trim_start_matches('_').len() + 1
        })
        .max()
        .unwrap_or(0);
    format!("{BASE}{}", "_".repeat(extra))
}

/// The byte whose address the [`ran_off_marker`] holds. Nothing reads it.
static RAN_OFF: u8 = 0;

/// The value the Engine passes to a prompt block's wrapper, which the
/// block returns only by running off its end: a light userdata
/// that holds the address of a private static, so no value a prompt can
/// build equals it.
pub(crate) fn ran_off_marker() -> Value {
    Value::LightUserData(LightUserData(
        std::ptr::from_ref(&RAN_OFF).cast_mut().cast::<c_void>(),
    ))
}

/// Whether `value` is the [`ran_off_marker`].
pub(crate) fn is_ran_off(value: &Value) -> bool {
    matches!(
        value,
        Value::LightUserData(pointer)
            if std::ptr::eq(pointer.0.cast_const().cast::<u8>(), &raw const RAN_OFF)
    )
}

/// The fixed temporary VM a chunk compiles in.
fn compiler() -> mlua::Result<Lua> {
    Lua::new_with(
        StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8,
        LuaOptions::default(),
    )
}

/// Compiles a named chunk in `lua`. Without `strip` the bytecode keeps
/// debug info, so a runtime error reports the chunk name and line. With
/// `strip` it drops debug info: the line of each instruction, the chunk's
/// name, and the names of locals and upvalues. A traceback then has `?` in
/// the place of the chunk's name and of an upvalue's name, and no line of
/// an instruction. The line that defines a function stays, and a traceback
/// prints it for a function that it finds no name for, as
/// `function <?:LINE>`.
fn compile_chunk(lua: &Lua, source: &str, chunk_name: &str, strip: bool) -> mlua::Result<Vec<u8>> {
    let function = lua.load(source).set_name(chunk_name).into_function()?;
    Ok(function.dump(strip))
}

/// Checks `source` as a whole chunk before wrapping it. Otherwise `end do`
/// could close the generated block and open another in its place.
fn compile_block(lua: &Lua, source: &str, chunk_name: &str) -> mlua::Result<Vec<u8>> {
    let marker = marker_name(source);
    // A to-be-closed local prevents tail calls in the author's body, keeping
    // the call line of `return f()` on the stack. Lua never closes nil.
    let guard = format!("local {marker}_site <close> = nil; ");
    lua.load(format!("{guard}{source}"))
        .set_name(chunk_name)
        .into_function()?;
    // Only the wrapper receives the marker. Tail-call the variadic body with
    // zero arguments so `return ...` forwards zero values. The `do` lets a
    // final `return` precede the trailer. Keep the prefix on line one and
    // start the trailer on a fresh line in case the source ends in a comment.
    compile_chunk(
        lua,
        &format!(
            "local {marker} = ...; return (function(...) {guard}do {source}\n\
             end return {marker} end)()"
        ),
        chunk_name,
        false,
    )
}

/// Shared immutable payload behind [`LuaProgram`].
#[derive(Debug, PartialEq, Eq)]
struct LuaProgramInner {
    source: String,
    bytecode: Vec<u8>,
    /// Name the chunk was compiled under: `line {source_line}` for a prompt
    /// block, which Lua renders in its errors as `[string "{chunk_name}"]`,
    /// and the explicit name for an internal chunk, which starts with `@`
    /// and renders as a file path. Mapping finds a chunk's lines by this
    /// name, so it must be unique among the programs one VM maps through,
    /// and short enough that Lua keeps it whole: under 45 bytes for a
    /// prompt block, and at most 59 after the `@` for an internal chunk.
    chunk_name: String,
    /// Parser location string that mapped runtime errors name (for example
    /// ``section `Web Search` epilog``).
    location: String,
    /// 1-based line number in the prompt source where this Lua region begins.
    ///
    /// A [`NonZeroU32`] so line zero is unrepresentable. Used together with
    /// chunk-relative line numbers from Lua runtime errors to produce an
    /// absolute prompt-source line: `source_line + chunk_line - 1`.
    source_line: NonZeroU32,
}

/// A compiled Lua 5.5 chunk ready to load into one or more process-local VMs.
///
/// One instance wraps an `Arc` holding the original source text, in-memory
/// bytecode compiled once by Lua 5.5, and positional metadata for diagnostics.
/// Cloning a `LuaProgram` shares that allocation instead of copying source or
/// bytecode, making it cheap to reuse across section VMs.
///
/// Build a prompt block with [`compile`](Self::compile) or a crate-embedded
/// Engine chunk with [`compile_internal`](Self::compile_internal). Neither
/// constructor runs the Lua code, and [`load`](Self::load) only materializes a
/// function in the supplied VM without calling it. The bytecode is strictly an
/// in-memory implementation detail: it is neither stable nor portable across
/// builds or processes and must not be persisted.
///
/// # Sensitivity
///
/// A program retains its original source verbatim and exposes it through
/// [`source`](Self::source). Prompt Lua source can contain sensitive material
/// such as system instructions, private policy text, or accidentally embedded
/// credentials, so treat [`source`](Self::source) as a diagnostic-only value:
/// do not log it at info level, echo it to untrusted sinks, or include it in a
/// model-facing message. [`location`](Self::location) and
/// [`source_line`](Self::source_line) hold only positional metadata and no
/// source text. This crate never logs the retained source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LuaProgram {
    inner: Arc<LuaProgramInner>,
}

impl LuaProgram {
    /// Compiles a prompt Lua block into Lua 5.5 bytecode without executing it.
    ///
    /// Choose this for author-written prompt blocks; choose
    /// [`compile_internal`](Self::compile_internal) for Lua source embedded in
    /// the Engine crate itself.
    ///
    /// Supply the raw block `source`, the prompt `file` path for error
    /// locations, a human-readable `location` label (such as a section prologue
    /// name), and the 1-based `source_line` where the block begins. When
    /// multiple blocks from the same prompt share a VM's error mapping, give
    /// each block a distinct `source_line` so its generated chunk name
    /// (`line {source_line}`) uniquely identifies it during line rewriting.
    ///
    /// What happens automatically:
    ///
    /// - The source is first syntax-checked on its own in a fresh, temporary
    ///   VM with only `string`, `table`, `math`, and `utf8` loaded, so constructs
    ///   like `end do` fail as written rather than closing the wrapper block.
    /// - Valid source is wrapped so it receives zero varargs, adds a
    ///   to-be-closed tail-call guard (`local {marker}_site <close> = nil;`)
    ///   that prevents tail-call elimination so top-level `return` calls keep
    ///   their traceback line numbers on the stack, and returns its first
    ///   argument only when execution runs off the end of the block. The
    ///   prefix stays on line 1 so `source` starts on line 1, and the trailer
    ///   starts on a fresh line after `source` (so a trailing comment cannot
    ///   swallow it), keeping chunk-relative line numbers aligned with
    ///   `source`.
    /// - The generated chunk name `line {source_line}` is at most 15 bytes,
    ///   staying short enough that Lua never truncates it in diagnostics.
    /// - [`source`](Self::source) retains the unwrapped `source` as passed.
    ///
    /// # Errors
    ///
    /// Compilation runs inside a disposable VM and leaves caller state
    /// unchanged, so retrying after fixing `source` is safe.
    ///
    /// - Returns [`ErrorCode::LuaCompile`](runvil_types::ErrorCode::LuaCompile)
    ///   when `source` fails to parse as standalone Lua, or when it parses alone
    ///   but hits a Lua limit (such as parser nesting depth) inside the
    ///   wrapper. The error message names `location`, `source_line`, and the
    ///   Lua error text; [`ErrorFact::Section`](runvil_types::ErrorFact::Section)
    ///   records `location`; the span points at the diagnostic's mapped line in
    ///   `file` (falling back to `source_line` if the diagnostic names no line
    ///   or the addition overflows `u32`); and the prose summarizes the failure
    ///   for the author.
    /// - Returns [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal)
    ///   located at this crate's Rust source if the temporary compiler VM
    ///   cannot be created.
    pub fn compile(
        source: &str,
        file: &str,
        location: &str,
        source_line: NonZeroU32,
    ) -> Result<Self> {
        let chunk_name = format!("{PROMPT_CHUNK_PREFIX}{source_line}");
        let bytecode = compiler()
            .map_err(|error| {
                error::make_internal_error("Lua compiler initialization failed").with_cause(&error)
            })
            .and_then(|lua| {
                compile_block(&lua, source, &chunk_name).map_err(|error| {
                    let diagnostic = match &error {
                        mlua::Error::SyntaxError { message, .. } => message.clone(),
                        other => other.to_string(),
                    };
                    let line = compile_line(&chunk_name, source_line, &diagnostic);
                    authored_at(
                        make_lua_compile_error(location, source_line.get(), &error.to_string()),
                        file,
                        Some(line),
                        Some(failure_text(&diagnostic)),
                    )
                })
            })?;
        Ok(Self {
            inner: Arc::new(LuaProgramInner {
                source: source.to_owned(),
                bytecode,
                chunk_name,
                location: location.to_owned(),
                source_line,
            }),
        })
    }

    /// Compiles a crate-embedded Engine Lua chunk without wrapping or executing it.
    ///
    /// Choose this for Engine-owned Lua shims and helpers; choose
    /// [`compile`](Self::compile) for author-written prompt blocks that need
    /// prompt-line mapping and ran-off-end detection.
    ///
    /// Embedded chunks follow three conventions:
    ///
    /// - **Embed:** supply `source` via `include_str!` so chunk line 1 matches
    ///   file line 1.
    /// - **`@`-name:** pass `chunk_name` prefixed with `@` so Lua renders it
    ///   verbatim as a file path instead of `[string "..."]`. `chunk_name` is
    ///   used as both the chunk name and [`location`](Self::location), is not
    ///   rewritten by prompt-line mapping when prefixed with `@`, and should
    ///   stay at most 59 bytes after the `@` so Lua prints the full name
    ///   without truncating it.
    /// - **Compile once:** initialize each embedded chunk once inside a
    ///   [`LazyLock`](std::sync::LazyLock) and clone the resulting `LuaProgram`
    ///   on each install. A failure here is a crate bug rather than an author
    ///   error.
    ///
    /// Compilation keeps full debug info (chunk name, line numbers, and
    /// local/upvalue names), sets [`source_line`](Self::source_line) to
    /// [`NonZeroU32::MIN`], and compiles in a temporary VM with only `string`,
    /// `table`, `math`, and `utf8` loaded.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::LuaRuntime`](runvil_types::ErrorCode::LuaRuntime)
    /// if the temporary compiler VM cannot be created or if `source` fails to
    /// compile. Nothing is executed and no caller state is modified.
    pub fn compile_internal(source: &str, chunk_name: &str) -> Result<Self> {
        Self::compile_embedded(source, chunk_name, false)
    }

    /// Returns the original, unwrapped Lua source retained for diagnostics.
    ///
    /// For programs built with [`compile`](Self::compile), this is the exact
    /// author text before the to-be-closed tail-call guard and ran-off wrapper
    /// were added.
    /// Because prompt source may contain sensitive text, treat the returned
    /// slice as diagnostic-only material: do not log it at info level, forward
    /// it to untrusted sinks, or place it in model-facing messages.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.inner.source
    }

    /// Returns the 1-based line number where this Lua region begins.
    ///
    /// For [`compile`](Self::compile), this is the prompt-source line supplied
    /// at compile time. For [`compile_internal`](Self::compile_internal), this
    /// is always [`NonZeroU32::MIN`] (line 1). This is safe positional metadata
    /// with no source text.
    #[must_use]
    pub fn source_line(&self) -> NonZeroU32 {
        self.inner.source_line
    }

    /// Loads this program's bytecode into `lua` as a callable function without
    /// running it.
    ///
    /// The bytecode is valid only inside the same process and is never meant
    /// for persistence. The returned [`Function`](mlua::Function) uses `lua`'s
    /// default environment.
    ///
    /// For a prompt block compiled with [`compile`](Self::compile), prefer
    /// [`SectionVm::start_block_coro`](crate::SectionVm::start_block_coro)
    /// rather than calling the loaded function yourself. The compiled wrapper
    /// returns its first argument only when the block runs off its end (and
    /// returns the block's own values on an explicit `return`, including
    /// `return` with no values or `return nil`). `start_block_coro` supplies
    /// the Engine's private ran-off marker automatically, attaches the
    /// cancellation hook, and maps runtime errors. If you invoke a
    /// `compile`-built function directly without that private marker, running
    /// off the end cannot be reliably distinguished from `return nil` (or
    /// `return <arg>` if you pass an argument).
    ///
    /// For an Engine chunk compiled with
    /// [`compile_internal`](Self::compile_internal), there is no wrapper, so
    /// the returned function runs `source` directly with whatever arguments you
    /// pass.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::LuaRuntime`](runvil_types::ErrorCode::LuaRuntime)
    /// if `lua` rejects the in-memory bytecode. Loading does not execute the
    /// chunk, so `lua`'s globals remain untouched and retrying in a compatible
    /// VM is safe.
    pub fn load(&self, lua: &Lua) -> Result<Function> {
        lua.load(self.inner.bytecode.as_slice())
            .into_function()
            .map_err(error::make_lua_error)
    }

    /// Compiles one of the crate's embedded Lua chunks with no debug info.
    ///
    /// A function of such a chunk has no line, as a C function has none.
    /// `error(text, level)` puts the position of the function at `level`
    /// in front of `text`, and puts nothing there for a function with no
    /// line. So a function of this chunk that stands in for a stock C
    /// function, and calls the author's code from its own frame, is to
    /// that code the frame the stock function is: one level, with no
    /// position.
    ///
    /// The cost is in what Lua says about the chunk itself. A failure
    /// Lua raises in a function of it starts with `?:?:`, a function it
    /// calls through an upvalue is named `?` in an argument error, and a
    /// traceback names no line of an instruction of it. The line that
    /// defines a function is kept, and a traceback prints that line for
    /// a function of the chunk that it finds no name for. `chunk_name`
    /// names the chunk in a compile failure only.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the temporary compiler VM cannot be
    /// created or the source fails to compile.
    pub(crate) fn compile_internal_stripped(source: &str, chunk_name: &str) -> Result<Self> {
        Self::compile_embedded(source, chunk_name, true)
    }

    /// Loads the compiled function into `lua` with `env` as its
    /// environment: the table every global the chunk names is read from
    /// and written to, in the chunk and in every function it defines.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the VM rejects the internally
    /// compiled bytecode.
    pub(crate) fn load_in(&self, lua: &Lua, env: mlua::Table) -> Result<Function> {
        lua.load(self.inner.bytecode.as_slice())
            .set_environment(env)
            .into_function()
            .map_err(error::make_lua_error)
    }

    /// Maps a Lua runtime failure to its ordered core outcome, for a chunk
    /// that ran beside `loaded`, the programs of the libraries loaded into
    /// its VM, from the prompt file `file`.
    ///
    /// A typed internal or substitution failure that already has a
    /// location returns as it was raised, so an internal failure keeps its
    /// Rust line. Context exhaustion, an Engine quota refusal and invalid
    /// model selections keep their typed failure and facts. Other failures
    /// return a `LuaRuntime` failure with
    /// each chunk-relative line rewritten to an absolute prompt-source line
    /// by the program that owns that chunk, this one first when two share a
    /// chunk name. Nested errors from other chunks (for example a fanout
    /// arm) are left unchanged. Each is placed on the first line the
    /// mapping rewrote, of `file`, when it has no location yet, and the
    /// quota and the runtime failure get the author prose of the failure's
    /// own text. Cancellation is the VM's to classify: a chunk the
    /// instruction hook aborted under the run's cancel flag is a
    /// `Canceled` failure before the raw error reaches here.
    pub(crate) fn map_runtime_error_among(
        &self,
        error: &mlua::Error,
        loaded: &[&[Self]],
        file: &str,
    ) -> Error {
        let typed = error.downcast_ref::<Error>();
        if let Some(located) = typed.filter(|typed| {
            matches!(typed.code, ErrorCode::Internal | ErrorCode::Substitution)
                && typed.at.is_some()
        }) {
            return located.clone();
        }
        let raw = lua_text(error);
        let owners: Vec<(&str, &str, NonZeroU32)> = std::iter::once(self)
            .chain(loaded.iter().flat_map(|group| group.iter()))
            .map(|program| {
                (
                    program.inner.chunk_name.as_str(),
                    program.location(),
                    program.inner.source_line,
                )
            })
            .collect();
        let (mapped, line) = map_chunk_line_to_absolute(&raw, &owners);
        let kept = typed.filter(|typed| {
            matches!(
                typed.code,
                ErrorCode::ContextExhausted | ErrorCode::LuaQuota | ErrorCode::InvalidValue
            )
        });
        let (failure, what) = match kept {
            Some(kept) => (kept.clone(), None),
            None => (make_lua_runtime_error(mapped), Some(root_text(error))),
        };
        authored_at(failure, file, line, what.as_deref().map(failure_text))
    }

    /// Returns the display location recorded at compile time for diagnostics.
    ///
    /// Mapped runtime errors use this label to identify the chunk: it is the
    /// `location` string passed to [`compile`](Self::compile), or the
    /// `chunk_name` passed to [`compile_internal`](Self::compile_internal).
    /// This is safe positional metadata with no source text.
    #[must_use]
    pub fn location(&self) -> &str {
        &self.inner.location
    }

    /// Compiles one of the crate's embedded Lua chunks, with no debug info
    /// when `strip` is set.
    fn compile_embedded(source: &str, chunk_name: &str, strip: bool) -> Result<Self> {
        let bytecode = compiler()
            .and_then(|lua| compile_chunk(&lua, source, chunk_name, strip))
            .map_err(error::make_lua_error)?;
        Ok(Self {
            inner: Arc::new(LuaProgramInner {
                source: source.to_owned(),
                bytecode,
                chunk_name: chunk_name.to_owned(),
                location: chunk_name.to_owned(),
                source_line: NonZeroU32::MIN,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the compile path's location, the runtime mapping's location
    //! and author prose, a quota refusal's among them, the typed failures the
    //! mapping keeps, the prompt line a block's chunk position names, and
    //! what a block called with the ran-off marker returns: the marker when
    //! it runs off its end, and its own values when it executes a `return`.

    use std::num::NonZeroU32;

    use mlua::{Lua, MultiValue};
    use runvil_types::{ErrorCode, ErrorFact, SourceSpan};
    use serde_json::Value;

    use super::{
        LuaProgram, compile_line, first_prompt_line, is_ran_off, map_chunk_line_to_absolute,
        prompt_line, ran_off_marker, without_engine_position,
    };
    use crate::error::{
        QuotaResource, make_context_exhausted_error, make_internal_error, make_lua_quota_error,
    };

    #[test]
    fn the_position_of_an_engine_chunk_goes_and_any_other_start_stays() {
        for (text, left) in [
            ("?:?: stack overflow", "stack overflow"),
            (
                "crates-engine/runvil-lua/src/__impl_stdlib_stock.lua:45: stack overflow",
                "stack overflow",
            ),
            ("crates-engine/runvil-lua/src/coro.rs:1: x\ny", "x\ny"),
            ("?:?: ?:?: x", "?:?: x"),
        ] {
            assert_eq!(without_engine_position(text), left);
        }
        for text in [
            "",
            "stack overflow",
            "[string \"line 1\"]:2: stack overflow",
            "?:?:x",
            "?:1: x",
            "crates-engine/runvil-lua/src/__impl_coro.lua: x",
            "crates-engine/runvil-lua/src/__impl_coro.lua:91:x",
            "crates-engine/runvil-lua/src/:91: x",
            "crates-engine/runvil-lua/src/deeper/chunk.lua:91: x",
            "crates-engine/runvil-lua/src/chunk\n.lua:91: x",
            "crates/other/src/chunk.lua:91: x",
        ] {
            assert_eq!(without_engine_position(text), text);
        }
    }

    /// The file every program here comes from.
    const FILE: &str = "agents/a.md";

    /// The region every program here is.
    const REGION: &str = "section `S` prologue";

    /// The line `n`.
    fn line(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).expect("tests pass non-zero lines")
    }

    /// `source` compiled as the block of [`REGION`] in [`FILE`] that starts on
    /// `start`.
    fn compiled(source: &str, start: u32) -> LuaProgram {
        LuaProgram::compile(source, FILE, REGION, line(start)).expect("the block compiles")
    }

    /// The failure running `program` in `lua` raises.
    fn raised(program: &LuaProgram, lua: &Lua) -> mlua::Error {
        program
            .load(lua)
            .expect("the bytecode loads")
            .call::<()>(())
            .expect_err("the block fails")
    }

    #[test]
    fn a_compile_line_maps_the_chunk_line_or_keeps_the_block_line() {
        let diagnostic = "[string \"line 40\"]:3: unexpected symbol near <eof>";
        assert_eq!(compile_line("line 40", line(40), diagnostic), line(42));
        assert_eq!(
            compile_line("line 41", line(41), diagnostic),
            line(41),
            "another chunk's line is not this block's"
        );
        assert_eq!(compile_line("line 40", line(40), "no chunk line"), line(40));
        let chunk = format!("line {}", u32::MAX);
        assert_eq!(
            compile_line(
                &chunk,
                NonZeroU32::MAX,
                &format!("[string \"{chunk}\"]:2: x")
            ),
            NonZeroU32::MAX,
            "an overflowing mapping keeps the block line"
        );
    }

    #[test]
    fn the_last_representable_line_survives_compile_and_runtime_diagnostics() {
        let start = u32::MAX - 1;
        let last = Some(SourceSpan::line(FILE, NonZeroU32::MAX));
        let error = LuaProgram::compile("local a = 1\nlocal b =", FILE, REGION, line(start))
            .expect_err("the second line is incomplete");
        assert_eq!(error.at, last);

        let program = compiled("local a = 1\nerror('boom')", start);
        let raw = raised(&program, &Lua::new());
        assert_eq!(program.map_runtime_error_among(&raw, &[], FILE).at, last);
        assert_eq!(prompt_line("line 4294967295", 1), Some(NonZeroU32::MAX));
        assert_eq!(prompt_line("line 4294967295", 2), None);
        assert_eq!(prompt_line("line 1", 0), None);
    }

    #[test]
    fn a_compile_failure_is_located_on_its_diagnostics_line_with_author_prose() {
        let error = LuaProgram::compile("local a = 1\nlocal b =", FILE, REGION, line(11))
            .expect_err("the block must not compile");
        let diagnostic = "[string \"line 11\"]:2: unexpected symbol near <eof>";
        assert_eq!(error.code, ErrorCode::LuaCompile);
        assert_eq!(
            error.message,
            format!("lua compilation error at {REGION} (line 11): syntax error: {diagnostic}")
        );
        assert_eq!(error.at, Some(SourceSpan::line(FILE, line(12))));
        assert_eq!(
            error.facts.get(&ErrorFact::Section),
            Some(&Value::from(REGION))
        );
        assert_eq!(
            error.prose,
            format!(
                "unexpected symbol near <eof>. {}",
                ErrorCode::LuaCompile.prose()
            )
        );
    }

    #[test]
    fn a_block_keeps_its_source_and_its_lines_behind_the_frame_guard() {
        let source = "local x = 1\nreturn x";
        let program = compiled(source, 30);
        assert_eq!(program.source(), source);
        let lua = Lua::new();
        let raw = raised(&compiled("local x = 1\nerror('boom')", 30), &lua);
        assert!(
            raw.to_string().contains("[string \"line 30\"]:2: boom"),
            "the guard adds no line: {raw}"
        );
    }

    /// What `source`, compiled as a block, returns when it is called in
    /// `lua` with the ran-off marker, as the Engine calls a block.
    fn called(lua: &Lua, source: &str) -> MultiValue {
        compiled(source, 1)
            .load(lua)
            .expect("the bytecode loads")
            .call(ran_off_marker())
            .expect("the block runs")
    }

    /// Whether `source`, compiled as a block, runs off its end: called with
    /// the marker, it returns the marker and nothing else.
    fn runs_off(source: &str) -> bool {
        let returned = called(&Lua::new(), source);
        returned.len() == 1 && returned.iter().all(is_ran_off)
    }

    #[test]
    fn only_the_marker_itself_is_the_ran_off_marker() {
        assert!(is_ran_off(&ran_off_marker()));
        assert!(
            !is_ran_off(&mlua::Value::NULL),
            "`json.null` is another light userdata"
        );
        assert!(!is_ran_off(&mlua::Value::Nil));
        assert!(!is_ran_off(&mlua::Value::Boolean(true)));
    }

    #[test]
    fn a_source_that_compiles_only_inside_the_do_block_is_refused_as_written() {
        // Between `do` and `end` each of these is balanced Lua. Alone, each
        // closes a block it never opened, and that is the diagnostic.
        for source in ["end do", "end\ndo", "local x = 1 end do x = 2"] {
            let error = LuaProgram::compile(source, FILE, REGION, line(11))
                .expect_err("the block must not compile");
            assert_eq!(error.code, ErrorCode::LuaCompile, "{source:?}");
            assert!(
                error
                    .message
                    .contains("[string \"line 11\"]:1: <eof> expected near 'end'"),
                "{source:?} fails as the source alone does: {}",
                error.message
            );
            assert_eq!(
                error.at,
                Some(SourceSpan::line(FILE, line(11))),
                "{source:?}"
            );
        }
    }

    #[test]
    fn a_block_with_no_return_runs_off_its_end_whatever_it_ends_in() {
        for source in [
            "",
            "\n",
            "-- only a comment",
            "local x = 1",
            "local x = 1 -- a comment on the last line",
            "local x = 1\n-- a comment line last\n",
            "local x = 1;",
            "--[[ a long comment ]]",
            "if false then return end",
            "if false then return 'never' end",
            "local function f() return 'inside' end\nf()",
            "for i = 1, 3 do local _ = i end",
        ] {
            assert!(runs_off(source), "{source:?} returns the marker");
        }
    }

    #[test]
    fn a_label_at_a_blocks_end_still_takes_a_goto_from_before_a_local() {
        // The label is a void statement at the end of its block, so the
        // local's scope ends before it, in the `do` block as in the chunk.
        assert!(runs_off("goto done\nlocal x = 1\n::done::"));
        assert!(runs_off("goto done\nlocal x = 1\n::done:: ;"));
    }

    #[test]
    fn an_executed_return_never_reaches_the_marker() {
        let lua = Lua::new();
        for source in [
            "return",
            "return;",
            "do return end",
            "if true then return end",
            "local function f() end\nreturn f()",
            "for _ = 1, 3 do return end",
        ] {
            assert!(
                called(&lua, source).is_empty(),
                "{source:?} returns no value at all"
            );
        }
        let nil = called(&lua, "return nil");
        assert!(
            nil.len() == 1 && nil.iter().all(mlua::Value::is_nil),
            "`return nil` returns one nil"
        );
        let pair = called(&lua, "return nil, 'text'");
        assert_eq!(pair.len(), 2, "`return nil, 'text'` returns both values");
        for (source, expected) in [
            ("return 'text'", "text"),
            (
                "local x = 'early'\nif x then return x end\nreturn 'late'",
                "early",
            ),
            ("return 7 -- a comment after the return", "7"),
        ] {
            let returned = called(&lua, source);
            let text = returned
                .iter()
                .next()
                .and_then(|value| value.to_string().ok());
            assert_eq!(text.as_deref(), Some(expected), "{source:?}");
            assert!(!returned.iter().any(is_ran_off), "{source:?}");
        }
    }

    #[test]
    fn a_blocks_varargs_are_empty_even_when_forwarded() {
        let lua = Lua::new();
        for source in [
            "return ...",
            "local function forward(...) return ... end\nreturn forward(...)",
        ] {
            assert!(called(&lua, source).is_empty(), "{source:?}");
        }
        assert!(runs_off("assert(select('#', ...) == 0)"));
    }

    #[test]
    fn author_globals_cannot_read_or_replace_the_marker() {
        assert!(runs_off(
            "assert(__runvil_ran_off == nil and __runvil_ran_off_ == nil)
             __runvil_ran_off, __runvil_ran_off_ = 1, 2
             __runvil_ran_off__site = 3
             assert(_G.__runvil_ran_off == 1 and _G.__runvil_ran_off_ == 2)
             assert(_G.__runvil_ran_off__site == 3)"
        ));
    }

    #[test]
    fn a_failure_on_a_blocks_last_line_keeps_its_line_before_the_trailer() {
        let lua = Lua::new();
        for (source, expected) in [
            ("error('boom')", "[string \"line 30\"]:1: boom"),
            ("local x = 1\nerror('boom')", "[string \"line 30\"]:2: boom"),
            (
                "local x = 1\n\nerror('boom') -- last",
                "[string \"line 30\"]:3: boom",
            ),
        ] {
            let raw = raised(&compiled(source, 30), &lua);
            assert!(raw.to_string().contains(expected), "{source:?}: {raw}");
        }
    }

    /// `depth` nested `do` blocks around one statement.
    fn nested(depth: usize) -> String {
        format!(
            "{}local x = 1 {}",
            "do ".repeat(depth),
            "end ".repeat(depth)
        )
    }

    #[test]
    fn the_wrapper_reports_its_nesting_limit_in_the_prompt_file() {
        let lua = Lua::new();
        let alone = |depth: usize| lua.load(nested(depth)).into_function().is_ok();
        let deepest = (1..1_000)
            .take_while(|&depth| alone(depth))
            .last()
            .expect("Lua compiles one `do` block");
        assert!(deepest < 999, "Lua limits how deep blocks nest");
        // Both the function expression and the `do` consume parser levels.
        let wrapped = (1..=deepest)
            .rev()
            .find(|&depth| LuaProgram::compile(&nested(depth), FILE, REGION, line(11)).is_ok())
            .expect("a nested block fits inside the wrapper");
        assert!(wrapped < deepest);
        let error = LuaProgram::compile(&nested(wrapped + 1), FILE, REGION, line(11))
            .expect_err("one more level fits only outside the wrapper");
        assert_eq!(error.code, ErrorCode::LuaCompile);
        assert_eq!(
            error.at.as_ref().map(|at| at.file.as_str()),
            Some(FILE),
            "the failure is placed in the prompt file"
        );
    }

    #[test]
    fn a_runtime_failure_is_located_on_its_mapped_line_with_author_prose() {
        let program = compiled("local x = 1\nerror('boom')", 50);
        let lua = Lua::new();
        let raw = raised(&program, &lua);
        let mapped = program.map_runtime_error_among(&raw, &[], FILE);
        let (message, _) =
            map_chunk_line_to_absolute(&raw.to_string(), &[("line 50", REGION, line(50))]);
        assert_eq!(mapped.code, ErrorCode::LuaRuntime);
        assert_eq!(mapped.message, message, "the message keeps its mapped text");
        assert_eq!(mapped.at, Some(SourceSpan::line(FILE, line(51))));
        assert_eq!(
            mapped.prose,
            format!("boom. {}", ErrorCode::LuaRuntime.prose())
        );
    }

    /// The failure running `program` raises in a Lua VM whose global `fail`
    /// raises `error` from Rust.
    fn raised_through(program: &LuaProgram, error: &runvil_types::Error) -> mlua::Error {
        let lua = Lua::new();
        let raise = error.clone();
        let fail = lua
            .create_function(move |_, ()| -> mlua::Result<()> {
                Err(mlua::Error::external(raise.clone()))
            })
            .expect("the callback builds");
        lua.globals()
            .set("fail", fail)
            .expect("the global installs");
        raised(program, &lua)
    }

    #[test]
    fn a_raised_internal_failure_keeps_its_rust_location_through_the_mapping() {
        let fault = make_internal_error("a test invariant broke");
        assert!(fault.at.is_some(), "an internal failure is located in Rust");
        let program = compiled("local x = 1\nfail()", 5);
        let mapped = program.map_runtime_error_among(&raised_through(&program, &fault), &[], FILE);
        assert_eq!(
            mapped, fault,
            "it is not recoded at the line that raised it"
        );
        let mut unlocated = fault;
        unlocated.at = None;
        let mapped =
            program.map_runtime_error_among(&raised_through(&program, &unlocated), &[], FILE);
        assert_eq!(
            (mapped.code, mapped.at),
            (ErrorCode::LuaRuntime, Some(SourceSpan::line(FILE, line(6)))),
            "one with no location has none to keep, so it maps as any other failure does"
        );
    }

    #[test]
    fn a_raised_context_exhaustion_is_placed_on_its_mapped_line() {
        let exhausted = make_context_exhausted_error("precheck");
        let program = compiled("local x = 1\nfail()", 5);
        let mapped =
            program.map_runtime_error_among(&raised_through(&program, &exhausted), &[], FILE);
        assert_eq!(
            (mapped.code, &mapped.message, &mapped.prose),
            (exhausted.code, &exhausted.message, &exhausted.prose),
            "it keeps its own failure and its prose"
        );
        assert_eq!(mapped.at, Some(SourceSpan::line(FILE, line(6))));
    }

    #[test]
    fn a_prompt_line_is_named_only_by_a_prompt_blocks_chunk() {
        assert_eq!(prompt_line("line 40", 3), Some(line(42)));
        assert_eq!(prompt_line("line 40", 0), Some(line(39)));
        for other in [
            "line 0",
            "line +4",
            "line ",
            "@pack:web",
            "probe",
            "lines 4",
        ] {
            assert_eq!(prompt_line(other, 3), None, "{other:?}");
        }
        assert_eq!(
            prompt_line(&format!("line {}", u32::MAX), 2),
            None,
            "an overflowing line is none"
        );
    }

    #[test]
    fn the_first_prompt_position_skips_function_markers_and_other_chunks() {
        let traceback = "stack traceback:\n\t[C]: in ?\n\
                     \t@crates-engine/runvil-lua/src/__impl_coro.lua:91: in function 'pcall'\n\
                     \t[string \"probe\"]:3: in function <[string \"line 7\"]:2>\n\
                     \t[string \"line 7\"]:4: in main chunk";
        assert_eq!(first_prompt_line(traceback), Some(line(10)));
        assert_eq!(
            first_prompt_line("in function <[string \"line 7\"]:2>"),
            None,
            "a function marker is no position"
        );
        assert_eq!(first_prompt_line("[string \"line 7\"]:: x"), None);
    }

    #[test]
    fn a_quota_refusal_raised_through_lua_is_recognized_at_the_boundary() {
        let lua = Lua::new();
        let log = lua
            .create_function(|_, ()| -> mlua::Result<()> {
                Err(mlua::Error::external(make_lua_quota_error(
                    QuotaResource::LogEvent,
                )))
            })
            .expect("the callback builds");
        lua.globals().set("log", log).expect("the global installs");
        let program = compiled("local x = 1\nlog()", 7);
        let mapped = program.map_runtime_error_among(&raised(&program, &lua), &[], FILE);
        let quota = make_lua_quota_error(QuotaResource::LogEvent);
        assert_eq!(
            (mapped.code, &mapped.message, &mapped.facts),
            (ErrorCode::LuaQuota, &quota.message, &quota.facts)
        );
        assert_eq!(mapped.at, Some(SourceSpan::line(FILE, line(8))));
        assert_eq!(
            mapped.prose,
            format!(
                "lua log event quota exceeded. {}",
                ErrorCode::LuaQuota.prose()
            )
        );
        let mimic = compiled("error('lua log event quota exceeded')", 7);
        assert_eq!(
            mimic
                .map_runtime_error_among(&raised(&mimic, &lua), &[], FILE)
                .code,
            ErrorCode::LuaRuntime,
            "an author who raises the same text fails as a runtime error"
        );
    }

    #[test]
    fn cloning_a_lua_program_shares_its_source_and_bytecode_allocation() {
        let original = compiled("local x = 1\nreturn x", 10);
        let cloned = original.clone();
        assert_eq!(original, cloned);
        assert!(
            std::ptr::eq(original.source().as_ptr(), cloned.source().as_ptr()),
            "cloning LuaProgram must share its Arc allocation rather than copying source and bytecode"
        );
    }
}
