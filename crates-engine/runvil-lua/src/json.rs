//! The `json` Engine global: a plain table, like `string`, holding
//! `json.null`, `json.array`, `json.decode`, `json.decode_lines`,
//! `json.encode`, and `json.encode_lines`.
//!
//! `json.null` is mlua's null sentinel, a light userdata with a null
//! pointer, and every decoded JSON null is that value. A marked list is a
//! table whose metatable is mlua's array metatable: every path that
//! converts Lua to JSON through mlua's `from_value` encodes it as a JSON
//! array, so `json.array()` sends `[]` where a plain empty table sends `{}`.
//! Null and list detection rely on the values themselves, never on fields
//! of the `json` table, so reassigning a field cannot break them.

use std::cmp::Ordering;
use std::ffi::c_void;
use std::fmt;

use mlua::{BorrowedBytes, Lua, LuaSerdeExt, LuaString, Table, Value};
use serde::de::{Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value as Json};

use crate::error::{self, Result, author_refusal};
use crate::order;
use crate::proxy::{Unsealed, key_step, key_text, unseal};
use crate::walk_budget::{DEPTH_LIMIT, HELD_KEY_LIMIT, TooLarge, WalkBudget};

/// Installs the `json` table as a global.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the table, its functions, or the
/// global cannot be created.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let json = lua.create_table().map_err(error::make_lua_error)?;
    json.raw_set("null", lua.null())
        .map_err(error::make_lua_error)?;
    json.raw_set(
        "array",
        lua.create_function(array).map_err(error::make_lua_error)?,
    )
    .map_err(error::make_lua_error)?;
    json.raw_set(
        "decode",
        lua.create_function(decode).map_err(error::make_lua_error)?,
    )
    .map_err(error::make_lua_error)?;
    json.raw_set(
        "decode_lines",
        lua.create_function(decode_lines)
            .map_err(error::make_lua_error)?,
    )
    .map_err(error::make_lua_error)?;
    json.raw_set(
        "encode",
        lua.create_function(encode).map_err(error::make_lua_error)?,
    )
    .map_err(error::make_lua_error)?;
    json.raw_set(
        "encode_lines",
        lua.create_function(encode_lines)
            .map_err(error::make_lua_error)?,
    )
    .map_err(error::make_lua_error)?;
    lua.globals()
        .raw_set("json", json)
        .map_err(error::make_lua_error)
}

/// `json.array(t)`: marks `t` as a list in place and returns it, or returns
/// a new empty marked list when called with no argument or nil. A table
/// already marked comes back unchanged; one with any other metatable is
/// refused, so a guarded or sealed table keeps its own.
fn array(lua: &Lua, value: Value) -> mlua::Result<Table> {
    let marker = lua.array_metatable();
    match value {
        Value::Nil => {
            let list = lua.create_table()?;
            list.set_metatable(Some(marker))?;
            Ok(list)
        }
        Value::Table(table) => match table.metatable() {
            None => {
                table.set_metatable(Some(marker))?;
                Ok(table)
            }
            Some(metatable) if metatable == marker => Ok(table),
            Some(_) => Err(author_refusal(
                "json.array: the table already has a metatable".to_owned(),
            )),
        },
        other => Err(author_refusal(format!(
            "json.array expects a table or no argument, got {}",
            other.type_name()
        ))),
    }
}

/// The most bytes of text a function that parses on the Rust heap takes,
/// because that parse runs outside the Lua memory limit.
const INPUT_LIMIT: usize = 8_388_608;

/// `json.decode(text)`: the one JSON document `text` holds, as Lua values.
fn decode(lua: &Lua, text: Value) -> mlua::Result<Value> {
    let bytes = text_input_within(text, "json.decode", INPUT_LIMIT)?;
    let document =
        // lint-allow(flattened-error): author_refusal structures the parse failure for Lua pcall
        json_of_text(&bytes).map_err(|error| author_refusal(format!("json.decode: {error}")))?;
    lua.to_value(&document)
}

/// `json.decode_lines(text)`: every JSON value `text` holds, in order, as a
/// marked list.
fn decode_lines(lua: &Lua, text: Value) -> mlua::Result<Value> {
    let bytes = text_input_within(text, "json.decode_lines", INPUT_LIMIT)?;
    let values = json_of_each_text(&bytes)
        // lint-allow(flattened-error): author_refusal structures the parse failure for Lua pcall
        .map_err(|error| author_refusal(format!("json.decode_lines: {error}")))?;
    lua.to_value(&values)
}

/// The bytes of `text`, the argument of `function`, checked before any
/// parsing: a string of at most `limit` bytes.
pub(crate) fn text_input_within(
    text: Value,
    function: &str,
    limit: usize,
) -> mlua::Result<BorrowedBytes> {
    let text = match text {
        Value::String(text) => text,
        other => {
            return Err(author_refusal(format!(
                "{function} expects a string, got {}",
                other.type_name()
            )));
        }
    };
    let bytes = text.as_bytes();
    if bytes.len() > limit {
        return Err(author_refusal(format!(
            "{function}: input exceeds the {limit}-byte limit"
        )));
    }
    Ok(bytes)
}

/// The JSON data `from_value` makes of `value`.
pub(crate) fn json_of(lua: &Lua, value: Value) -> mlua::Result<Json> {
    lua.from_value::<PlainJson>(value)
        .map(|PlainJson(json)| json)
}

/// The JSON data of the one document `text` holds.
pub(crate) fn json_of_text(text: &[u8]) -> serde_json::Result<Json> {
    serde_json::from_slice::<PlainJson>(text).map(|PlainJson(json)| json)
}

/// The JSON data of every document `text` holds, in order.
pub(crate) fn json_of_each_text(text: &[u8]) -> serde_json::Result<Vec<Json>> {
    serde_json::Deserializer::from_slice(text)
        .into_iter::<PlainJson>()
        .map(|document| document.map(|PlainJson(json)| json))
        .collect()
}

/// What `from_value` says of `key` as a key of a table that it reads as
/// a map, or `None` for a key that it takes.
pub(crate) fn key_refusal(key: Value) -> Option<mlua::Error> {
    Name.deserialize(mlua::serde::Deserializer::new(key)).err()
}

/// JSON data that reads every key of a map as a name.
struct PlainJson(Json);

impl<'de> Deserialize<'de> for PlainJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(JsonVisitor).map(PlainJson)
    }
}

/// Reads one value as `serde_json::Value` reads it, in the same words.
struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Json, E> {
        Ok(Json::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Json, E> {
        Ok(Json::from(value))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Json, E> {
        Ok(Json::from(value))
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Json, E> {
        // lint-allow(result-to-default): non-finite f64 has no JSON number and maps to Null
        Ok(Number::from_f64(value).map_or(Json::Null, Json::Number))
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Json, E> {
        Ok(Json::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Json, E> {
        Ok(Json::String(value))
    }

    fn visit_none<E>(self) -> std::result::Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_unit<E>(self) -> std::result::Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> std::result::Result<Json, A::Error> {
        let mut list = Vec::new();
        while let Some(PlainJson(item)) = items.next_element()? {
            list.push(item);
        }
        Ok(Json::Array(list))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> std::result::Result<Json, A::Error> {
        let mut object = Map::new();
        while let Some(name) = entries.next_key_seed(Name)? {
            let PlainJson(value) = entries.next_value()?;
            object.insert(name, value);
        }
        Ok(Json::Object(object))
    }
}

/// Reads the key of a map, which is a string.
struct Name;

impl<'de> DeserializeSeed<'de> for Name {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<String, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for Name {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E>(self, name: &str) -> std::result::Result<String, E> {
        Ok(name.to_owned())
    }

    fn visit_string<E>(self, name: String) -> std::result::Result<String, E> {
        Ok(name)
    }
}

/// What a table's keys make it.
enum Shape {
    /// Keys exactly 1 to n.
    List,
    /// Every key a string, or an unmarked table with no keys.
    Object,
    /// Keys that break the rules, with the first rule broken.
    Broken(Rule),
}

/// A key rule a table breaks.
enum Rule {
    MarkedKey(&'static str),
    KeyType(&'static str),
    Mixed,
    Missing(i64),
}

impl Rule {
    /// The message's text after the path.
    fn text(&self) -> String {
        match self {
            Rule::MarkedKey(kind) => format!("is marked as a list but has a {kind} key"),
            Rule::KeyType(kind) => key_type(kind),
            Rule::Mixed => "mixes list items and named keys".to_owned(),
            Rule::Missing(item) => missing_list_item(*item),
        }
    }
}

/// What a refusal says of a table with a key of the type `kind`, which
/// no object has, after the table's path.
pub(crate) fn key_type(kind: &str) -> String {
    format!("has a {kind} key; object keys must be strings")
}

/// What a refusal says of a list that lacks the item `item`, after the
/// list's path.
pub(crate) fn missing_list_item(item: i64) -> String {
    format!("is missing list item [{item}]")
}

/// The shape a table's sorted `keys` give it, checking the rules in order.
fn shape(keys: &TableKeys, marked: bool) -> mlua::Result<Shape> {
    let mut items = 0usize;
    let mut first_non_item = None;
    let mut first_non_object_key = None;
    for index in 1..=keys.len {
        let key: Value = keys.list.raw_get(index)?;
        if matches!(key, Value::Integer(_)) {
            items += 1;
        } else {
            if first_non_item.is_none() {
                first_non_item = Some(key.type_name());
            }
            if !matches!(key, Value::String(_)) && first_non_object_key.is_none() {
                first_non_object_key = Some(key.type_name());
            }
        }
    }
    if marked {
        if let Some(kind) = first_non_item {
            return Ok(Shape::Broken(Rule::MarkedKey(kind)));
        }
    } else {
        if let Some(kind) = first_non_object_key {
            return Ok(Shape::Broken(Rule::KeyType(kind)));
        }
        if items == 0 {
            return Ok(Shape::Object);
        }
        if items < keys.len {
            return Ok(Shape::Broken(Rule::Mixed));
        }
    }
    Ok(match missing_item(keys, items)? {
        Some(item) => Shape::Broken(Rule::Missing(item)),
        None => Shape::List,
    })
}

/// The first of 1 to `count` absent from the integer `keys`, which are in
/// ascending order.
fn missing_item(keys: &TableKeys, count: usize) -> mlua::Result<Option<i64>> {
    let mut expected: i64 = 1;
    for index in 1..=keys.len {
        let Value::Integer(key) = keys.list.raw_get::<Value>(index)? else {
            continue;
        };
        match key.cmp(&expected) {
            Ordering::Less => {}
            Ordering::Equal => expected += 1,
            Ordering::Greater => break,
        }
    }
    let count = i64::try_from(count).unwrap_or(i64::MAX);
    Ok((expected <= count).then_some(expected))
}

/// A table's sorted keys held in a Lua list so Rust holds one reference
/// rather than one per key.
struct TableKeys {
    list: Table,
    len: usize,
    held: usize,
}

/// A table's keys in visiting order, and how many of them hold a Lua
/// reference. Gives `None` as soon as more than `room` keys hold references.
fn entries(lua: &Lua, table: &Table, room: usize) -> mlua::Result<Option<TableKeys>> {
    let list = lua.create_table()?;
    let mut len = 0_usize;
    let mut held = 0;
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        if matches!(
            &key,
            Value::String(_)
                | Value::Table(_)
                | Value::Function(_)
                | Value::Thread(_)
                | Value::UserData(_)
                | Value::Other(_)
        ) {
            held += 1;
            if held > room {
                return Ok(None);
            }
        }
        len += 1;
        list.raw_set(len, key)?;
    }
    order::sort_keys(&list, len)?;
    Ok(Some(TableKeys { list, len, held }))
}

/// `json.encode(value [, options])`: `value` as one line of compact JSON.
fn encode(lua: &Lua, (value, options): (Value, Value)) -> mlua::Result<LuaString> {
    const FUNCTION: &str = "json.encode";
    let debug = debug_option(lua, &options, FUNCTION)?;
    let json = to_json(lua, FUNCTION, debug, &value)?;
    let text = serde_json::to_string(&json)
        // lint-allow(flattened-error): author_refusal structures the serialization failure for Lua pcall
        .map_err(|error| author_refusal(format!("{FUNCTION}: {error}")))?;
    lua.create_string(text)
}

/// The JSON value `value` converts to under the `json.encode` rules, in
/// debug mode when `debug` is set.
pub(crate) fn to_json(lua: &Lua, prefix: &str, debug: bool, value: &Value) -> mlua::Result<Json> {
    Encoder::new(lua, prefix, debug).value(value, 1)
}

/// The JSON value that a write of `value` to `target` stores: `value`
/// under the `json.encode` rules, except that a float with no fractional
/// part stays a float.
pub(crate) fn to_stored_json(
    lua: &Lua,
    target: &dyn Fn() -> String,
    level: usize,
    value: &Value,
) -> mlua::Result<Json> {
    let mut encoder = Encoder {
        target: Some(target),
        keeps_floats: true,
        ..Encoder::new(lua, "", false)
    };
    encoder.value(value, level)
}

/// `json.encode_lines(list [, options])`: each item of `list` encoded by
/// the `json.encode` rules and followed by a newline.
fn encode_lines(lua: &Lua, (list, options): (Value, Value)) -> mlua::Result<LuaString> {
    const FUNCTION: &str = "json.encode_lines";
    let debug = debug_option(lua, &options, FUNCTION)?;
    let Value::Table(list) = list else {
        return Err(author_refusal(format!(
            "{FUNCTION} expects a list, got {}",
            list.type_name()
        )));
    };
    // Drop each converted row before reading the next. Keep the first
    // writer failure pending: a later conversion error takes precedence.
    let mut output = Ok(Vec::new());
    Encoder::new(lua, FUNCTION, debug).each_item(&list, |item| {
        // lint-allow(swallowed-error): output retains the first writer error for propagation after validation
        let Ok(bytes) = &mut output else {
            return;
        };
        match serde_json::to_writer(&mut *bytes, &item) {
            Ok(()) => bytes.push(b'\n'),
            Err(error) => output = Err(error),
        }
    })?;
    let bytes = output
        // lint-allow(flattened-error): author_refusal structures the serialization failure for Lua pcall
        .map_err(|error| author_refusal(format!("{FUNCTION}: {error}")))?;
    lua.create_string(&bytes)
}

/// Reads the optional second argument of `json.encode` / `json.encode_lines`.
fn debug_option(lua: &Lua, options: &Value, function: &str) -> mlua::Result<bool> {
    let table = match options {
        Value::Nil => return Ok(false),
        Value::Table(table) => match unseal(lua, table)? {
            Unsealed::Data(data) => data,
            Unsealed::Unreadable(label) => {
                return Err(author_refusal(format!(
                    "{function}: options cannot be read ({label}); \
                     copy the fields you need into a plain table"
                )));
            }
        },
        other => {
            return Err(author_refusal(format!(
                "{function}: options must be a table, got {}",
                other.type_name()
            )));
        }
    };
    let Some(keys) = entries(lua, &table, HELD_KEY_LIMIT)? else {
        return Err(too_large_for(function, None));
    };
    let mut debug = false;
    for index in 1..=keys.len {
        let key: Value = keys.list.raw_get(index)?;
        if !matches!(&key, Value::String(name) if name == "debug") {
            return Err(author_refusal(format!(
                "{function}: unknown option {}",
                key_text(&key)
            )));
        }
        let value: Value = table.raw_get(key)?;
        let Value::Boolean(flag) = value else {
            return Err(author_refusal(format!(
                "{function}: option debug must be a boolean, got {}",
                value.type_name()
            )));
        };
        debug = flag;
    }
    Ok(debug)
}

/// The refusal for a value too large to walk: past the value budget, the
/// byte budget, or the held-key limit.
fn too_large_for(prefix: &str, target: Option<&dyn Fn() -> String>) -> mlua::Error {
    match target {
        Some(target) => author_refusal(format!("{} is too large to store", target())),
        None => author_refusal(format!("{prefix}: value is too large to encode")),
    }
}

/// Why a string or a key that is not UTF-8 cannot be encoded, the text
/// after the path.
pub(crate) const NOT_UTF8: &str = "is not valid UTF-8";

/// Why NaN or an infinity cannot be encoded.
const NOT_FINITE: &str = "is not a finite number";

/// Why a table on its own path cannot be encoded.
const CYCLE: &str = "contains itself";

/// Why a sealed view whose data cannot be read, labelled by `label`,
/// cannot be encoded.
fn unreadable(label: &str) -> String {
    format!("cannot be read ({label}); copy the fields you need into a plain table")
}

/// Why a table nested past the depth limit cannot be encoded.
pub(crate) fn too_deep() -> String {
    format!("is nested more than {DEPTH_LIMIT} levels deep")
}

/// One walk over a value.
struct Encoder<'a> {
    prefix: &'a str,
    target: Option<&'a dyn Fn() -> String>,
    keeps_floats: bool,
    debug: bool,
    lua: &'a Lua,
    marker: Table,
    path: Vec<Value>,
    tables: Vec<*const c_void>,
    budget: WalkBudget,
    held: usize,
    #[cfg(test)]
    owned_key_bytes: usize,
}

impl<'a> Encoder<'a> {
    fn new(lua: &'a Lua, prefix: &'a str, debug: bool) -> Self {
        Self {
            prefix,
            target: None,
            keeps_floats: false,
            debug,
            lua,
            marker: lua.array_metatable(),
            path: Vec::new(),
            tables: Vec::new(),
            budget: WalkBudget::for_vm(lua),
            held: 0,
            #[cfg(test)]
            owned_key_bytes: 0,
        }
    }

    fn too_large(&self) -> mlua::Error {
        too_large_for(self.prefix, self.target)
    }

    fn charge_node(&mut self) -> mlua::Result<()> {
        self.budget
            .charge_node()
            .map_err(|TooLarge| self.too_large())
    }

    fn charge_bytes(&mut self, count: usize) -> mlua::Result<()> {
        self.budget
            .charge_bytes(count)
            .map_err(|TooLarge| self.too_large())
    }

    fn error(&self, failure: &str) -> mlua::Error {
        let mut shown = match self.target {
            Some(target) => target(),
            None => format!("{}: value", self.prefix),
        };
        for key in &self.path {
            shown.push_str(&key_step(key));
        }
        shown.push(' ');
        shown.push_str(failure);
        author_refusal(shown)
    }

    // A debug walk can visit many unsupported values. Build only the text
    // the caller receives.
    fn fail(
        &self,
        failure: impl FnOnce() -> mlua::Error,
        placeholder: impl FnOnce() -> String,
    ) -> mlua::Result<Json> {
        if self.debug {
            Ok(Json::String(placeholder()))
        } else {
            Err(failure())
        }
    }

    fn value(&mut self, value: &Value, level: usize) -> mlua::Result<Json> {
        self.charge_node()?;
        match value {
            Value::Nil => Ok(Json::Null),
            Value::LightUserData(pointer) if pointer.0.is_null() => Ok(Json::Null),
            Value::Boolean(flag) => Ok(Json::Bool(*flag)),
            Value::Integer(integer) => Ok(Json::from(*integer)),
            Value::Number(number) => match self.number(*number) {
                Some(json) => Ok(json),
                None if self.debug => Ok(Json::String(non_finite_text(*number).to_owned())),
                None => Err(self.error(NOT_FINITE)),
            },
            Value::String(text) => {
                self.charge_bytes(text.as_bytes().len())?;
                match text.to_str() {
                    Ok(text) => Ok(Json::String(text.to_owned())),
                    Err(_) if self.debug => Ok(Json::String(text.to_string_lossy())),
                    Err(_) => Err(self.error(NOT_UTF8)),
                }
            }
            Value::Table(table) => self.table(table, level),
            other => {
                let kind = other.type_name();
                self.fail(
                    || self.error(&format!("must be JSON data, got {kind}")),
                    || match other {
                        Value::Function(_) | Value::Thread(_) => format!("[{kind}]"),
                        _ => "[userdata]".to_owned(),
                    },
                )
            }
        }
    }

    fn number(&self, number: f64) -> Option<Json> {
        if self.keeps_floats {
            Number::from_f64(number).map(Json::Number)
        } else {
            finite(number)
        }
    }

    fn table(&mut self, table: &Table, level: usize) -> mlua::Result<Json> {
        let data = match unseal(self.lua, table)? {
            Unsealed::Data(data) => data,
            Unsealed::Unreadable(label) => {
                return self.fail(
                    || self.error(&unreadable(&label)),
                    || format!("[cannot read: {label}]"),
                );
            }
        };
        let pointer = data.to_pointer();
        if self.tables.contains(&pointer) {
            return self.fail(|| self.error(CYCLE), || "[cycle]".to_owned());
        }
        if level > DEPTH_LIMIT {
            return self.fail(|| self.error(&too_deep()), || "[too deep]".to_owned());
        }
        let keys = self.keys_of(&data)?;
        let shape = shape(&keys, self.is_marked(&data))?;
        self.tables.push(pointer);
        self.held += keys.held;
        let encoded = match shape {
            Shape::List => self.list(&data, &keys, level).map(Json::Array),
            Shape::Object => self.object(&data, &keys, level),
            Shape::Broken(_) if self.debug => self.fallback(&data, &keys, level),
            Shape::Broken(rule) => Err(self.error(&rule.text())),
        };
        self.held -= keys.held;
        self.tables.pop();
        encoded
    }

    fn keys_of(&self, data: &Table) -> mlua::Result<TableKeys> {
        entries(self.lua, data, HELD_KEY_LIMIT.saturating_sub(self.held))?
            .ok_or_else(|| self.too_large())
    }

    fn is_marked(&self, table: &Table) -> bool {
        table
            .metatable()
            .is_some_and(|metatable| metatable == self.marker)
    }

    fn list(&mut self, data: &Table, keys: &TableKeys, level: usize) -> mlua::Result<Vec<Json>> {
        let mut items = Vec::with_capacity(keys.len);
        self.visit_list(data, keys, level, |item| items.push(item))?;
        Ok(items)
    }

    fn visit_list(
        &mut self,
        data: &Table,
        keys: &TableKeys,
        level: usize,
        mut emit: impl FnMut(Json),
    ) -> mlua::Result<()> {
        for index in 1..=keys.len {
            let key: Value = keys.list.raw_get(index)?;
            let value: Value = data.raw_get(&key)?;
            self.path.push(key);
            let item = self.value(&value, level + 1);
            self.path.pop();
            emit(item?);
        }
        Ok(())
    }

    /// Encodes an object whose keys are all strings, checking every key's
    /// text before reading or encoding any value.
    fn object(&mut self, data: &Table, keys: &TableKeys, level: usize) -> mlua::Result<Json> {
        for index in 1..=keys.len {
            let key: Value = keys.list.raw_get(index)?;
            if let Value::String(ref name) = key {
                self.charge_bytes(name.as_bytes().len())?;
                if !self.debug && name.to_str().is_err() {
                    self.path.push(key);
                    let error = self.error(NOT_UTF8);
                    self.path.pop();
                    return Err(error);
                }
            }
        }
        let mut object = Map::with_capacity(keys.len);
        for index in 1..=keys.len {
            let key: Value = keys.list.raw_get(index)?;
            let value: Value = data.raw_get(&key)?;
            // Keep the Lua handle for diagnostics. Only a value that will
            // enter the object needs an owned copy of its field name.
            self.path.push(key);
            let encoded = self.value(&value, level + 1);
            let key = self.path.pop();
            let encoded = encoded?;
            let Some(Value::String(name)) = key else {
                return Err(mlua::Error::external(error::make_internal_error(
                    "an encoded object field must have a string key",
                )));
            };
            let name = match name.to_str() {
                Ok(text) => text.to_owned(),
                Err(_) => name.to_string_lossy(),
            };
            #[cfg(test)]
            {
                self.owned_key_bytes += name.len();
            }
            object.insert(name, encoded);
        }
        Ok(Json::Object(object))
    }

    fn fallback(&mut self, data: &Table, keys: &TableKeys, level: usize) -> mlua::Result<Json> {
        let mut object = Map::with_capacity(keys.len);
        for index in 1..=keys.len {
            let key: Value = keys.list.raw_get(index)?;
            let name = match &key {
                Value::Boolean(flag) => flag.to_string(),
                Value::Integer(integer) => integer.to_string(),
                Value::Number(number) => finite(*number).map_or_else(
                    || non_finite_text(*number).to_owned(),
                    |json| json.to_string(),
                ),
                Value::String(name) => name.to_string_lossy(),
                _ => continue,
            };
            self.charge_bytes(name.len())?;
            let value: Value = data.raw_get(key)?;
            let encoded = self.value(&value, level + 1)?;
            object.insert(name, encoded);
        }
        Ok(Json::Object(object))
    }

    fn each_item(&mut self, list: &Table, emit: impl FnMut(Json)) -> mlua::Result<()> {
        let data = match unseal(self.lua, list)? {
            Unsealed::Data(data) => data,
            Unsealed::Unreadable(label) => return Err(self.error(&unreadable(&label))),
        };
        let keys = self.keys_of(&data)?;
        let marked = self.is_marked(&data);
        let mut has_items = false;
        for index in 1..=keys.len {
            if matches!(keys.list.raw_get::<Value>(index)?, Value::Integer(_)) {
                has_items = true;
                break;
            }
        }
        if !marked && !has_items && keys.len > 0 {
            let key: Value = keys.list.raw_get(1)?;
            return Err(author_refusal(format!(
                "{} expects a list, got a table with a {} key",
                self.prefix,
                key.type_name()
            )));
        }
        if let Shape::Broken(rule) = shape(&keys, marked)? {
            return Err(self.error(&rule.text()));
        }
        self.tables.push(data.to_pointer());
        let result = self.visit_list(&data, &keys, 0, emit);
        self.tables.pop();
        result
    }
}

/// The JSON number `number` encodes as.
fn finite(number: f64) -> Option<Json> {
    if let Some(whole) = order::f64_to_i64(number) {
        return Some(Json::from(whole));
    }
    Number::from_f64(number).map(Json::Number)
}

/// Debug mode's text for a number with no JSON form.
const fn non_finite_text(number: f64) -> &'static str {
    if number.is_nan() {
        "NaN"
    } else if number > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    }
}

#[cfg(test)]
mod tests {
    use super::{Encoder, Json, Lua, Value};

    #[test]
    fn a_failed_field_does_not_copy_its_key_or_its_ancestors() {
        let lua = Lua::new();
        let nested = lua
            .load(
                "local k = string.rep('z', 65536)
                 return { a = 1, [k] = { [k] = function() end } }",
            )
            .eval::<Value>()
            .unwrap();
        let mut encoder = Encoder::new(&lua, "json.encode", false);
        let error = encoder.value(&nested, 1).unwrap_err();
        let step = format!(".{}... (65536 bytes)", "z".repeat(64));
        let message = format!("value{step}{step} must be JSON data, got function");
        assert!(error.to_string().contains(&message));
        assert_eq!(encoder.owned_key_bytes, 1, "only the successful field a");
        assert!(encoder.path.is_empty());
    }

    #[test]
    fn a_bad_nested_key_restores_the_path_without_owning_names() {
        let lua = Lua::new();
        let value = lua
            .load(r"return { outer = { ['\xff'] = 1 } }")
            .eval::<Value>()
            .unwrap();
        let mut encoder = Encoder::new(&lua, "json.encode", false);
        let error = encoder.value(&value, 1).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("value.outer.\u{fffd} is not valid UTF-8")
        );
        assert!(encoder.path.is_empty());
        assert_eq!(encoder.owned_key_bytes, 0);
    }

    #[test]
    fn only_the_selected_json_failure_text_is_built() {
        let lua = Lua::new();
        let debug = Encoder::new(&lua, "json.encode", true);
        let strict = Encoder::new(&lua, "json.encode", false);
        let text = debug
            .fail(|| panic!("unused refusal"), || "[cycle]".to_owned())
            .unwrap();
        assert_eq!(text, Json::String("[cycle]".to_owned()));
        let error = strict
            .fail(
                || strict.error("contains itself"),
                || panic!("unused placeholder"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("contains itself"));
    }
}
