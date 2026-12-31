//! The standard-library functions a section VM replaces.
//!
//! A run with the same seed, start time, and answers must produce the same
//! result. Four stock functions read something no run input fixes:
//! `math.randomseed` with no argument and `table.sort` read the clock and a
//! memory address, and `tostring` and `string.format` print the address of a
//! table, function, thread, or userdata. [`install`] replaces each with a
//! function whose result depends only on its arguments and on the VM's
//! generator, which starts from a fixed seed until
//! [`SectionVm::seed_random`](crate::SectionVm::seed_random) gives it the
//! run's. The same chunk holds `table.concat`, which measures default raw
//! table length up to the first `nil` and lets a value with a `__tostring`
//! metamethod join like a string.
//!
//! The Lua side is two chunks. `__impl_stdlib.lua` holds the replacements
//! and compiles with no debug info, so a replacement has no line and no
//! name for a variable, as the C function it replaces has none.
//! `error(text, 2)` in a metamethod the replacement calls then puts no
//! position in front of `text`, and `error(text, 3)` puts the position of
//! the author's call there, as under the stock function. A failure Lua
//! raises in the replacement itself, such as a read of a value that takes
//! none, names no variable of the replacement and starts with `?:?:`,
//! which [`engine_position_len`](crate::program::engine_position_len)
//! finds wherever the Engine reads a failure. `__impl_stdlib_stock.lua`
//! holds the calls of the stock functions and keeps its debug info, which
//! marks a failure Lua raises there.
//!
//! The Rust side answers what the replacements cannot ask in Lua:
//! [`unaddressed`], [`made_name`], [`length_refusal`], [`order_refusal`],
//! and [`type_refusal`] read a metamethod as Lua finds it.
//! Lua code cannot read the metatable of a userdata, or one that
//! `__metatable` covers, or tell a Rust callback's failure from any other
//! userdata. [`argument_error`] reads how the author's call of a
//! replacement is written, which names the replacement in an argument
//! error, as stock Lua names the stock function.
//!
//! A capture makes no protected call and no Lua string while it takes a
//! value and refuses nothing: it reads a metamethod by a name that
//! [`Events`] made once. `mlua` makes a string under a protected call,
//! and Lua counts a protected call among its nested C calls. A `__len`
//! that calls the replacement again would otherwise reach Lua's limit of
//! those inside the capture, and the failure would be a Rust callback's,
//! an error table, where Lua's own is the string `C stack overflow`.
//! Two things still make a string: the read of a userdata, whose
//! metatable `mlua` reads by a Rust string alone, and [`made_name`],
//! which copies a `__name` with a zero byte in it and the message of a
//! Rust callback's failure.
//!
//! A replacement asks before it takes a length or compares two values
//! whether Lua can call the `__len` or the `__lt`. In a Lua function Lua
//! says which metamethod it could not call, as in `attempt to call a
//! number value (metamethod 'len')`, and in a C function it does not.
//! Every other refusal of Lua's has the stock function's words in a
//! replacement. A protected call around the operation would keep those
//! words out too, and would also catch a failure of the author's
//! metamethod: the handler of the author's `xpcall` would then run after
//! the metamethod's frame is gone and its variables are closed, and the
//! Engine would read the failing line from the replacement's raise.

use std::borrow::Cow;
use std::io::Write as _;
use std::sync::{Arc, LazyLock};

use mlua::{Function, Lua, LuaString, Table, Value, Variadic};
use runvil_types::Error;

use crate::error::{self, Result};
use crate::error_value::failure_message;
use crate::program::LuaProgram;

/// Replaces `math.randomseed`, `tostring`, `string.format`, `table.concat`,
/// and `table.sort` on a fresh VM, and seeds its generator with a fixed
/// value.
///
/// Must run after the `_G` guard is installed, whose `setmetatable` the
/// chunk captures, while the `rawget` global is still there, which the
/// chunk captures too, and before any other chunk captures a function
/// this one replaces. It must also run before the run's memory limit is
/// set, which [`Events`] gives the reason for.
///
/// The `mistyped` function made here is the one of the VM: [`mistyped`]
/// gives it to a chunk installed later, so nothing makes an [`Events`]
/// under the run's limit.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the chunk cannot load or run.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let events = Arc::new(Events::new(lua).map_err(error::make_lua_error)?);
    let strings = events.strings.clone();
    let read = Arc::clone(&events);
    let unaddressed = lua
        .create_function(move |_, value: Value| {
            Ok(match unaddressed(&read, &value)? {
                Shown::AsName(name) => (Some(name), Value::Nil, false),
                Shown::AsMade => (None, Value::Nil, true),
                Shown::By(rendering) => (None, rendering, false),
                Shown::AsType => (None, Value::Nil, false),
            })
        })
        .map_err(error::make_lua_error)?;
    let read = Arc::clone(&events);
    let made_name = lua
        .create_function(move |lua, value: Value| made_name(lua, &read, &value))
        .map_err(error::make_lua_error)?;
    let read = Arc::clone(&events);
    let unmeasured = lua
        .create_function(move |lua, list: Value| {
            let (refusal, raw) = length_refusal(&read, &list)?;
            Ok((text(lua, refusal)?, raw))
        })
        .map_err(error::make_lua_error)?;
    let read = Arc::clone(&events);
    let unordered = lua
        .create_function(move |lua, (left, right): (Value, Value)| {
            text(lua, order_refusal(&read, &left, &right)?)
        })
        .map_err(error::make_lua_error)?;
    let mistyped = lua
        .create_function(
            move |lua, (value, expected, wanted): (Value, LuaString, Variadic<LuaString>)| {
                text(
                    lua,
                    type_refusal(&events, &value, &expected.as_bytes(), &wanted)?,
                )
            },
        )
        .map_err(error::make_lua_error)?;
    lua.set_named_registry_value(MISTYPED_REGISTRY, &mistyped)
        .map_err(error::make_lua_error)?;
    let argument_error = argument_error(lua).map_err(error::make_lua_error)?;
    let stock = STOCK_PROGRAM
        .as_ref()
        .map_err(Error::clone)?
        .load(lua)?
        .call::<Table>(&argument_error)
        .map_err(error::make_lua_error)?;
    let captures = (
        unaddressed,
        made_name,
        unmeasured,
        unordered,
        mistyped,
        stock,
        argument_error,
        strings,
    );
    STDLIB_PROGRAM
        .as_ref()
        .map_err(Error::clone)?
        .load(lua)?
        .call::<()>(captures)
        .map_err(error::make_lua_error)
}

/// The Lua function `mistyped(value, expected, ...)`, which gives
/// [`type_refusal`] of a value for the type `expected` and the events
/// after it, nil where the value is taken. The Engine's `xpcall` names a
/// handler that it refuses by it too.
///
/// [`install`] makes the function, and this is that one.
///
/// # Errors
/// Returns the `mlua` error of a read of the registry that fails, or of
/// a VM that [`install`] did not run on.
pub(crate) fn mistyped(lua: &Lua) -> mlua::Result<Function> {
    lua.named_registry_value(MISTYPED_REGISTRY)
}

/// The Lua function `argument_error(level, function, argument, reason)`,
/// which gives the text stock Lua refuses an argument with
/// (`luaL_argerror` in `lauxlib.c`), for a function the Engine writes in
/// Lua in place of a stock one. That function is the one at `level`,
/// where 1 is the function that calls this one, `function` is its name in
/// the library, as in `table.sort`, `argument` is the number of the
/// argument, and `reason` is what stock Lua says of it.
///
/// Stock Lua names the function as the call is written, and so does this:
/// by the variable or the field of the call, which Lua reads from the
/// code of the caller. For a call written `value:name(...)` the count
/// leaves the value out, and a refusal of the value itself reads `calling
/// 'name' on bad self`. A caller that is no Lua code, such as `pcall`,
/// writes no name, and the name is then `function`. A replacement that
/// runs a metamethod is such a caller too, as the C function it stands
/// in for is: Lua would name the event, as in `index`.
///
/// A tail call leaves nothing of the call to read, so the name is then
/// the last part of `function`, which is what `return table.sort(list)`
/// has in stock Lua.
///
/// # Errors
/// Returns the `mlua` error of a function that cannot be created.
pub(crate) fn argument_error(lua: &Lua) -> mlua::Result<Function> {
    lua.create_function(
        |lua, (level, function, argument, reason): (usize, LuaString, i64, LuaString)| {
            let function = function.as_bytes();
            let called = lua.inspect_stack(level, |frame| {
                let tail_call = frame.is_tail_call();
                let names = frame.names();
                let name = names.name.map(|name| name.into_owned().into_bytes());
                (name, names.name_what == Some("method"), tail_call)
            });
            let (name, method): (Cow<'_, [u8]>, bool) = match called {
                Some((Some(_), ..)) if stands_for_c(lua, level + 1)? => {
                    (Cow::Borrowed(&function), false)
                }
                Some((Some(name), method, _)) => (Cow::Owned(name), method),
                Some((None, _, true)) => {
                    let field = function.rsplit(|byte| *byte == b'.').next();
                    (Cow::Borrowed(field.unwrap_or(&function)), false)
                }
                _ => (Cow::Borrowed(&function), false),
            };
            let argument = argument - i64::from(method);
            let reason = reason.as_bytes();
            let mut out = Vec::with_capacity(32 + name.len() + reason.len());
            if method && argument == 0 {
                out.extend_from_slice(b"calling '");
                out.extend_from_slice(&name);
                out.extend_from_slice(b"' on bad self (");
                out.extend_from_slice(&reason);
                out.push(b')');
            } else {
                let _ = write!(&mut out, "bad argument #{argument} to '");
                out.extend_from_slice(&name);
                out.extend_from_slice(b"' (");
                out.extend_from_slice(&reason);
                out.push(b')');
            }
            lua.create_string(&out)
        },
    )
}

/// The registry key of the `mistyped` function that [`install`] makes.
const MISTYPED_REGISTRY: &str = "runvil.stdlib.mistyped";

/// How many `__call` metamethods Lua follows from a value that is no
/// function before it refuses the call, `MAX_CCMT` in Lua's `lstate.h`.
const CALL_CHAIN: usize = 15;

/// The source Lua reports for a function of a chunk with no debug info.
const NO_SOURCE: &str = "=?";

/// Whether the function at `level` stands in for a C function of stock
/// Lua: it is of an Engine chunk with no debug info and is no part of
/// the guard of the globals. The guard stands for no stock function. It
/// runs a handler of the author's for the read or the write that the
/// author's code makes, which Lua names by its event.
///
/// # Errors
/// Returns the `mlua` error of a read of the guard that fails.
fn stands_for_c(lua: &Lua, level: usize) -> mlua::Result<bool> {
    let engine = lua.inspect_stack(level, |frame| {
        (frame.source().source.as_deref() == Some(NO_SOURCE)).then(|| frame.function())
    });
    match engine.flatten() {
        Some(function) => Ok(!crate::globals::is_guard(lua, &function)?),
        None => Ok(false),
    }
}

/// What the captures read a metamethod with: the name of each event they
/// ask for, and the one metatable all strings share. [`install`] makes
/// both once, on a fresh VM, far below the memory limit that a VM has
/// from its start.
///
/// A read by a name that is a Lua string already makes no string, so it
/// needs no memory and no protected call. No Lua code of a section VM
/// can put another metatable in the place of the strings' one, and
/// `Lua::type_metatable` pushes an empty string with no protected call
/// around the push. A memory error of that push ends the process where
/// no Lua code runs, and inside a callback it would leave through the
/// Rust frames of the callback. So nothing takes that metatable again
/// once the run's limit is set.
struct Events {
    tostring: LuaString,
    len: LuaString,
    lt: LuaString,
    call: LuaString,
    name: LuaString,
    strings: Option<Table>,
    plain_guard: Option<Table>,
}

impl Events {
    /// # Errors
    /// Returns the `mlua` error of a string that cannot be created.
    fn new(lua: &Lua) -> mlua::Result<Self> {
        Ok(Self {
            tostring: lua.create_string("__tostring")?,
            len: lua.create_string("__len")?,
            lt: lua.create_string("__lt")?,
            call: lua.create_string("__call")?,
            name: lua.create_string("__name")?,
            strings: lua.type_metatable::<LuaString>(),
            plain_guard: crate::globals::plain_guard_table(lua)?,
        })
    }
}

/// How a section VM prints a value that stock Lua prints with an address:
/// a table, function, thread, or userdata.
enum Shown {
    /// As this text: the `__name` of a table or a userdata with no
    /// `__tostring`, which Lua prints in front of the address, where the
    /// name holds no zero byte.
    AsName(LuaString),
    /// As the text [`made_name`] makes: a `__name` that holds a zero
    /// byte, of a table or a userdata with no `__tostring`, and a Rust
    /// callback's failure.
    AsMade,
    /// By this `__tostring` metamethod.
    By(Value),
    /// As the name `type` gives, with no `__tostring` and no `__name`.
    AsType,
}

/// How a section VM prints `value`.
///
/// Stock Lua prints a table as `{name}: {address}`. The address is where
/// the allocator put the value, which no run input fixes, so a section VM
/// prints the name alone. `mlua` prints a callback's failure as its own
/// text for it, which holds such an address when the failure is a table
/// that a metamethod raised.
///
/// It copies neither a name nor a message, whose size the author sets:
/// [`made_name`] does, when a replacement asks for the text. The stock
/// `string.format` makes the text of an argument when it reaches the
/// conversion, after it has taken every conversion in front.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails.
fn unaddressed(events: &Events, value: &Value) -> mlua::Result<Shown> {
    if let Value::Error(_) = value {
        return Ok(Shown::AsMade);
    }
    let rendering = metamethod(events, value, &events.tostring)?;
    if rendering != Value::Nil {
        return Ok(Shown::By(rendering));
    }
    let Value::String(name) = metamethod(events, value, &events.name)? else {
        return Ok(Shown::AsType);
    };
    // Stock Lua prints the name as a C string, which ends at its first
    // zero byte. A name with none is printed as the string it is, with no
    // copy of it.
    let cut = c_end(&name.as_bytes()).is_some();
    Ok(if cut {
        Shown::AsMade
    } else {
        Shown::AsName(name)
    })
}

/// The text a section VM prints for a `value` with no `__tostring`, made
/// as a Lua string: [`failure_message`] of a Rust callback's failure, a
/// `__name` that is a string up to its first zero byte, and for any
/// other value the name `type` gives.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails, or of a
/// string that cannot be created.
fn made_name(lua: &Lua, events: &Events, value: &Value) -> mlua::Result<LuaString> {
    if let Value::Error(failure) = value {
        return lua.create_string(failure_message(lua, failure));
    }
    let Value::String(name) = metamethod(events, value, &events.name)? else {
        return lua.create_string(base_type_name(value));
    };
    let bytes = name.as_bytes();
    lua.create_string(&bytes[..c_end(&bytes).unwrap_or(bytes.len())])
}

/// The text Lua refuses `#list` with for a `__len` it cannot call, and
/// `None` otherwise, paired with whether `list` is a table that uses
/// default raw table length. A string's length is its byte count
/// regardless of `__len`.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails.
fn length_refusal(events: &Events, list: &Value) -> mlua::Result<(Option<Vec<u8>>, bool)> {
    let handler = metamethod(events, list, &events.len)?;
    if handler == Value::Nil {
        return Ok((None, list.is_table()));
    }
    if list.is_string() {
        return Ok((None, false));
    }
    Ok((call_refusal(events, handler)?, false))
}

/// The text Lua refuses `left < right` with for a `__lt` it cannot call,
/// and `None` otherwise: the first `__lt` of the two, the left one's
/// first, is one Lua can call, or neither has one, which Lua refuses in
/// the stock function's words. The caller passes two values that are not
/// both numbers and not both strings, which Lua compares with no
/// metamethod.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails.
fn order_refusal(events: &Events, left: &Value, right: &Value) -> mlua::Result<Option<Vec<u8>>> {
    let mut handler = metamethod(events, left, &events.lt)?;
    if handler == Value::Nil {
        handler = metamethod(events, right, &events.lt)?;
    }
    if handler == Value::Nil {
        return Ok(None);
    }
    call_refusal(events, handler)
}

/// The name stock Lua gives the type of an argument it refuses, `None`
/// when it takes `value` where the type `expected` belongs: a value of
/// that type, or a value of another type whose metatable holds every one
/// of `wanted`, which is how a stock function of `table` takes a value
/// that is no table as its list. With no event, only a value of the type
/// is taken.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails.
fn type_refusal(
    events: &Events,
    value: &Value,
    expected: &[u8],
    wanted: &[LuaString],
) -> mlua::Result<Option<Vec<u8>>> {
    if base_type_name(value) == expected {
        return Ok(None);
    }
    let mut taken = !wanted.is_empty();
    for event in wanted {
        taken = taken && metamethod(events, value, event)? != Value::Nil;
    }
    if taken {
        return Ok(None);
    }
    argument_type_name(events, value).map(|name| Some(name.into_owned()))
}

/// The text Lua refuses a call of `callee` with, `None` when it calls it:
/// `callee` is a function, or [`CALL_CHAIN`] or fewer `__call` metamethods
/// lead from it to one.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails.
fn call_refusal(events: &Events, mut callee: Value) -> mlua::Result<Option<Vec<u8>>> {
    for _ in 0..=CALL_CHAIN {
        if callee.is_function() {
            return Ok(None);
        }
        let next = metamethod(events, &callee, &events.call)?;
        if next == Value::Nil {
            let name = type_name(events, &callee)?;
            return Ok(Some([b"attempt to call a ", &*name, b" value"].concat()));
        }
        callee = next;
    }
    Ok(Some(b"'__call' chain too long".to_vec()))
}

/// The metamethod `event` of `value` as Lua finds it, read raw from the
/// metatable of a table or a userdata and from the one metatable all
/// strings share. Nil for a value of any other type: none of them has a
/// metatable in a section VM but the failure of a Rust callback, whose
/// metatable holds a `__tostring` alone of the events that this module
/// asks for, and the one caller that asks for it takes a failure first.
///
/// # Errors
/// Returns the `mlua` error of a metatable read that fails.
fn metamethod(events: &Events, value: &Value, event: &LuaString) -> mlua::Result<Value> {
    match value {
        Value::Table(table) => match table.metatable() {
            Some(real) if events.plain_guard.as_ref() != Some(&real) => real.raw_get(event),
            _ => Ok(Value::Nil),
        },
        Value::UserData(userdata) => match userdata.metatable() {
            Ok(metatable) => match event.to_str() {
                Ok(name) => metatable.get(&*name),
                Err(_) => metatable.get(event.to_string_lossy()),
            },
            Err(_) => Ok(Value::Nil),
        },
        Value::String(_) => match &events.strings {
            Some(strings) => strings.raw_get(event),
            None => Ok(Value::Nil),
        },
        _ => Ok(Value::Nil),
    }
}

/// The name of the type of `value` in a failure Lua raises about an
/// operation on it.
fn type_name(events: &Events, value: &Value) -> mlua::Result<Cow<'static, [u8]>> {
    let name = match value {
        Value::Table(_) | Value::UserData(_) => metamethod(events, value, &events.name)?,
        _ => Value::Nil,
    };
    Ok(match name {
        Value::String(name) => Cow::Owned(c_string(&name)),
        _ => Cow::Borrowed(base_type_name(value)),
    })
}

/// The name of the type of `value` where a stock function refuses it as an
/// argument.
fn argument_type_name(events: &Events, value: &Value) -> mlua::Result<Cow<'static, [u8]>> {
    Ok(match (metamethod(events, value, &events.name)?, value) {
        (Value::String(name), _) => Cow::Owned(c_string(&name)),
        (_, Value::LightUserData(_)) => Cow::Borrowed(b"light userdata"),
        (_, value) => Cow::Borrowed(base_type_name(value)),
    })
}

/// The name `type` gives for `value`. Lua has one name for a light and a
/// full userdata, and a Rust callback's failure is a userdata. It has one
/// for an integer and a float.
fn base_type_name(value: &Value) -> &'static [u8] {
    match value {
        Value::LightUserData(_) | Value::Error(_) => b"userdata",
        Value::Integer(_) | Value::Number(_) => b"number",
        value => value.type_name().as_bytes(),
    }
}

/// `name` as stock Lua prints it, as a C string, which ends at its first
/// zero byte.
fn c_string(name: &LuaString) -> Vec<u8> {
    let name = name.as_bytes();
    name[..c_end(&name).unwrap_or(name.len())].to_vec()
}

/// Where `name` ends as a C string, which is at its first zero byte, or
/// `None` for a name with none.
fn c_end(name: &[u8]) -> Option<usize> {
    name.iter().position(|byte| *byte == 0)
}

/// `text` as a Lua string, nil for `None`.
fn text(lua: &Lua, text: Option<Vec<u8>>) -> mlua::Result<Option<LuaString>> {
    text.map(|text| lua.create_string(text)).transpose()
}

/// The replacement chunk's name, which only a failure to compile it
/// shows.
const STDLIB_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_stdlib.lua";

/// The replacement source.
const STDLIB_SOURCE: &str = include_str!("__impl_stdlib.lua");

/// The replacement program, with no debug info.
static STDLIB_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal_stripped(STDLIB_SOURCE, STDLIB_CHUNK_NAME));

/// The name of the chunk of the stock functions' calls.
const STOCK_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_stdlib_stock.lua";

/// The source of the stock functions' calls.
const STOCK_SOURCE: &str = include_str!("__impl_stdlib_stock.lua");

/// The program of the stock functions' calls.
static STOCK_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal(STOCK_SOURCE, STOCK_CHUNK_NAME));

#[cfg(test)]
mod tests {
    use super::{STDLIB_CHUNK_NAME, STDLIB_SOURCE, STOCK_CHUNK_NAME, STOCK_SOURCE};
    use crate::tests::assert_chunk_name_resolves;

    #[test]
    fn the_chunk_name_resolves_to_the_embedded_file() {
        assert_chunk_name_resolves("STDLIB_CHUNK_NAME", STDLIB_CHUNK_NAME, STDLIB_SOURCE);
        assert_chunk_name_resolves("STOCK_CHUNK_NAME", STOCK_CHUNK_NAME, STOCK_SOURCE);
    }
}
