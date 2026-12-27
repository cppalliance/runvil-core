//! Deterministic `pairs`/`next` for section VMs.
//!
//! Lua leaves a table's hash traversal order unspecified, so two runs (or two
//! fresh VMs) can visit the same table differently. [`install_deterministic_iteration`]
//! replaces the `pairs` and `next` globals with one deterministic walk, in
//! the order of [`WalkPlace`]: the integer keys from 1 up by value, then
//! the other keys by the shared [`order::SortKey`] order (booleans, then
//! numbers, then strings). A table that holds a key of any other type is
//! refused, as the end of this text explains. A `__pairs` metamethod on a
//! table's or a userdata's metatable still wins, as in stock Lua; any
//! other non-table value, a userdata without `__pairs` included, is
//! refused.
//!
//! The place of a key is the key's own. It does not follow `#t`, which for
//! a table with a gap in its indices is any index before a gap, picked
//! with the seed of the state ([`order::listed`] tells more). So a list
//! walks in index order, a table with a gap walks the same way in every
//! run, and a key keeps its place when the block clears another.
//!
//! A sealed view (see [`crate::proxy::unseal`]) walks as the table it
//! stands for: the keys are its data table's, each value is the one a
//! read through the view gives, and the state `pairs` returns is the view
//! itself, so a walk never hands out the data table.
//!
//! `pairs` captures that order once and advances it by position, so a key
//! whose value becomes `nil` mid-traversal is skipped rather than visited with
//! a nil value. `next` stays stateless and reads the
//! live table on each call: its answer is the least key after the one it was
//! given, whether the table still holds that one or the block cleared it.
//! So a loop of `next` that clears keys as it goes meets every key left
//! once.
//! One step of `next` reads every key of the table, so a loop of `next`
//! over `n` keys costs `n * n` reads, where `pairs` sorts once.
//!
//! Rust holds no Lua reference for a walk between two steps, and a fixed
//! number within one. `mlua` gives every Lua value a Rust value holds a
//! slot on one stack of about a million, and panics when it cannot get one.
//! So `pairs` writes the keys to a Lua list one at a time, sorts their
//! places as plain data, moves each key of the list to its slot, and hands
//! the list to an iterator that is a Lua function (`__impl_iteration.lua`,
//! which tells what an iterator in Rust did). `next` keeps one candidate
//! while it reads. Both give the table's own keys: a copy of a string key
//! would cost its length again from the VM's memory.
//!
//! The ordering covers every boolean, number, and string key: a string that
//! is not valid UTF-8 sorts by its bytes with the other strings, and an
//! infinite number by its value with the other numbers. A table, function,
//! userdata, or thread key has no place in it. Only the memory address tells
//! two such keys apart, Lua's own `next` orders them by a hash of that
//! address, and the address differs from one run to the next. So `pairs` and
//! `next` refuse a table that holds such a key, and `next` refuses one as
//! the key to go on from, and a NaN, which no table holds and which has no
//! place that is the same on two processors. A walk that visited them in
//! Lua's order would let a block act on the layout of memory; one that
//! dropped them would lose data without a word. The table itself stays
//! usable: `t[key]` reads and writes it, and only a walk is refused.

use std::cmp::Ordering;
use std::sync::LazyLock;

use mlua::{Function, Lua, MultiValue, Table, Value};
use runvil_types::Error;

use crate::error::{self, Result};
use crate::order::{self, FirstRefusal, WalkPlace};
use crate::program::LuaProgram;
use crate::proxy::view_data;

/// Installs the deterministic `next` and `pairs` globals, replacing the base
/// library's hash-order versions.
///
/// Must run while the `rawget` global is still there, which the iterator
/// chunk captures.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the iterator chunk cannot load or run,
/// or if either global cannot be created or installed.
pub(crate) fn install_deterministic_iteration(lua: &Lua) -> Result<()> {
    let make_iterator = ITERATION_PROGRAM
        .as_ref()
        .map_err(Error::clone)?
        .load(lua)?
        .call::<Function>(())
        .map_err(error::make_lua_error)?;
    let globals = lua.globals();
    let next_fn = lua
        .create_function(|lua, (table, previous): (Table, Value)| {
            let data = view_data(lua, &table)?;
            // The table is refused before the key is, so the key's refusal waits
            // for the read below, which then takes no candidate.
            let after = match &previous {
                Value::Nil => Ok(None),
                Value::Number(number) if number.is_nan() => Err(mlua::Error::runtime(
                    "'next' got NaN as the key to go on from: no table holds a NaN key",
                )),
                key => {
                    let place = match key {
                        Value::Number(number) => match order::f64_to_i64(*number) {
                            Some(integer) => WalkPlace::of(&Value::Integer(integer)),
                            None => WalkPlace::of(key),
                        },
                        other => WalkPlace::of(other),
                    };
                    // lint-allow(flattened-error): place returns &'static str type name with no source chain
                    place.map(Some).map_err(|type_name| {
                        mlua::Error::runtime(format!(
                            "'next' walks boolean, number, and string keys only: got a {type_name} \
                             key to go on from"
                        ))
                    })
                }
            };
            let mut least: Option<(WalkPlace, Value, Value)> = None;
            let mut unplaced = FirstRefusal::default();
            for pair in data.pairs::<Value, Value>() {
                let (key, value) = pair?;
                if value.is_nil() {
                    continue;
                }
                let later = match match &after {
                    Ok(Some(after)) => after
                        .compare_value(&key)
                        .map(|order| order == Ordering::Less),
                    Ok(None) => order::check_walk_key(&key).map(|()| true),
                    Err(_) => order::check_walk_key(&key).map(|()| false),
                } {
                    Ok(later) => later,
                    Err(type_name) => {
                        unplaced.refuse(&key, type_name);
                        continue;
                    }
                };
                if !later {
                    continue;
                }
                let earlier = match &least {
                    Some((least, ..)) => match least.compare_value(&key) {
                        Ok(order) => order == Ordering::Greater,
                        Err(type_name) => {
                            unplaced.refuse(&key, type_name);
                            continue;
                        }
                    },
                    None => true,
                };
                if earlier && let Ok(place) = WalkPlace::of(&key) {
                    least = Some((place, key, value));
                }
            }
            unplaced
                .into_result()
                .map_err(|type_name| refused("next", type_name))?;
            after?;
            Ok(least.map_or((Value::Nil, Value::Nil), |(_, key, value)| (key, value)))
        })
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("next", &next_fn)
        .map_err(error::make_lua_error)?;
    let pairs_fn = lua
        .create_function(move |lua, value: Value| pairs(lua, &make_iterator, value))
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("pairs", pairs_fn)
        .map_err(error::make_lua_error)
}

/// The refusal of a table that holds a key the walk order has no place for,
/// in the name of the function the author called.
fn refused(function: &str, type_name: &str) -> mlua::Error {
    mlua::Error::runtime(format!(
        "'{function}' walks boolean, number, and string keys only: the table has a {type_name} \
         key, which has no order that is the same in two runs"
    ))
}

/// The `pairs(value)` replacement: a `__pairs` metamethod's results when the
/// table's or userdata's metatable holds one, otherwise a stateful iterator
/// over the table's walk order, where a sealed view is read as the table it
/// stands for. A userdata without `__pairs` is refused like any other
/// non-table value, and so is a table that holds a key with no place in the
/// walk order. `make_iterator` is the function of the iterator chunk.
fn pairs(lua: &Lua, make_iterator: &Function, value: Value) -> mlua::Result<MultiValue> {
    let metamethod = match &value {
        Value::Table(table) => match table.metatable() {
            Some(metatable) => metatable.raw_get::<Value>("__pairs")?,
            None => Value::Nil,
        },
        // mlua exposes no metatable for a userdata it did not create or one
        // already destructed, so such a value is refused like any userdata
        // without `__pairs`.
        Value::UserData(userdata) => match userdata.metatable() {
            Ok(metatable) => metatable.get::<Value>("__pairs")?,
            Err(_) => Value::Nil,
        },
        _ => Value::Nil,
    };
    match metamethod {
        Value::Nil => {}
        Value::Function(callable) => return callable.call::<MultiValue>(value),
        other => {
            return Err(mlua::Error::runtime(format!(
                "attempt to call a {} value (metamethod '__pairs')",
                other.type_name()
            )));
        }
    }
    let table = match value {
        Value::Table(table) => table,
        other => {
            return Err(mlua::Error::runtime(format!(
                "bad argument #1 to 'pairs' (table expected, got {})",
                other.type_name()
            )));
        }
    };
    // Capture the walk order once, then advance it by position. Advancing a
    // snapshot rather than re-deriving order from the live table means a key
    // cleared mid-loop reads as nil and is skipped, and no key-based lookup
    // can end the walk early. A key the loop adds is not in the snapshot, so
    // the refusal looks at the table as it was when the walk began.
    let data = view_data(lua, &table)?;
    let listed = order::listed(&data)?;
    let order = lua.create_table()?;
    let mut places = Vec::new();
    let mut unplaced = FirstRefusal::default();
    for pair in data.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let in_list = matches!(&key, Value::Integer(index)
            if usize::try_from(*index).is_ok_and(|index| (1..=listed).contains(&index)));
        if value.is_nil() || in_list {
            continue;
        }
        match WalkPlace::of(&key) {
            Ok(place) => {
                places.push(place);
                order.raw_set(places.len(), key)?;
            }
            Err(type_name) => unplaced.refuse(&key, type_name),
        }
    }
    unplaced
        .into_result()
        .map_err(|type_name| refused("pairs", type_name))?;
    order::sort_list(&order, 0, &places, WalkPlace::compare)?;
    let count = places.len();
    let iterator = make_iterator.call::<Function>((data, order, listed, count))?;
    let mut iterator_value = MultiValue::new();
    iterator_value.push_back(Value::Function(iterator));
    iterator_value.push_back(Value::Table(table));
    iterator_value.push_back(Value::Nil);
    Ok(iterator_value)
}

/// The iterator chunk's name.
const ITERATION_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_iteration.lua";

/// The iterator chunk's source.
const ITERATION_SOURCE: &str = include_str!("__impl_iteration.lua");

/// The iterator chunk's program.
static ITERATION_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal(ITERATION_SOURCE, ITERATION_CHUNK_NAME));

#[cfg(test)]
#[path = "iteration-tests.rs"]
mod tests;
