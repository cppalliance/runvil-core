//! The read-only proxy every seal builds on - `sys`, the `args` table of
//! the chain's arguments and each table inside it, a table `item` of a
//! spawned task chain and each table inside it, a sealed prelude
//! global, and a prelude's `var` view - the key
//! formatter their refusals and field paths share, and [`unseal`], which
//! resolves registered Engine views in O(1) via a weak-keyed registry table.
//! [`view_len`] and [`view_data`] make a view measure and walk as the
//! table it stands for.
//! `tools.stats` and `tools.packs` build on the walkable [`read_only_walk`].
//! Tool and Pack objects share [`registry_object`] and [`add_frozen_guard`].

use std::fmt;

use mlua::{
    AnyUserData, Function, Lua, MaybeSend, MetaMethod, MultiValue, Table, UserDataMethods, Value,
};

/// Registry slot caching the shared stateless `__len` metamethod function for
/// table-backed Engine views so per-table proxies hold zero Rust `Table`
/// references on `mlua`'s auxiliary stack.
const VIEW_LEN_REGISTRY: &str = "runvil.view_len";

/// Weak-keyed registry map from every Engine view proxy to its backing
/// target: the backing `Table` for table-backed views (`args`, `item`,
/// `var`, Pack prelude `var` views, sealed Pack prelude tables), or the
/// label `String` for function-backed views (`sys`, `tools.packs`,
/// `tools.stats`).
const VIEW_BACKING_REGISTRY: &str = "runvil.view_backing";

/// Returns (creating on first use) the weak-keyed `VIEW_BACKING_REGISTRY`
/// table on `lua`.
fn view_backing_registry(lua: &Lua) -> mlua::Result<Table> {
    if let Value::Table(registry) = lua.named_registry_value::<Value>(VIEW_BACKING_REGISTRY)? {
        return Ok(registry);
    }
    let registry = lua.create_table()?;
    let weak_keys = lua.create_table()?;
    weak_keys.raw_set("__mode", "k")?;
    registry.set_metatable(Some(weak_keys))?;
    lua.set_named_registry_value(VIEW_BACKING_REGISTRY, &registry)?;
    Ok(registry)
}

/// Registers an Engine view `proxy` in [`VIEW_BACKING_REGISTRY`] under
/// `backing` (`Value::Table(data)` or `Value::String(label)`). If `backing`
/// is itself a registered Engine view, records its resolved target directly
/// so every [`unseal`] finishes in one O(1) `raw_get`.
pub(crate) fn register_view(lua: &Lua, proxy: &Table, backing: Value) -> mlua::Result<()> {
    let registry = view_backing_registry(lua)?;
    let resolved = match &backing {
        Value::Table(target) => match registry.raw_get::<Value>(target)? {
            Value::Nil => backing,
            existing => existing,
        },
        _ => backing,
    };
    registry.raw_set(proxy, resolved)
}

/// Renders a table key for a refusal: a string as its text, an integer as
/// its digits, and any other key by its type name.
pub(crate) fn key_text(key: &Value) -> impl fmt::Display + '_ {
    KeyText(key)
}

struct KeyText<'a>(&'a Value);

impl fmt::Display for KeyText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Value::String(name) => {
                // Match from_utf8_lossy without building a second full string.
                for chunk in name.as_bytes().utf8_chunks() {
                    f.write_str(chunk.valid())?;
                    if !chunk.invalid().is_empty() {
                        f.write_str("�")?;
                    }
                }
                Ok(())
            }
            Value::Integer(index) => index.fmt(f),
            other => f.write_str(other.type_name()),
        }
    }
}

/// Renders the step from a table to its field `key`, as a path shows it:
/// the [`name_step`] of a string key, and the [`index_step`] of any
/// other, its key rendered by [`key_text`].
pub(crate) fn key_step(key: &Value) -> String {
    match key {
        Value::String(name) => name_step(&name.as_bytes()),
        other => index_step(key_text(other)),
    }
}

/// Renders the step to the field `name`: `.name`, the name as [`quoted`]
/// gives it, so the step of a name of any size is small.
pub(crate) fn name_step(name: &[u8]) -> String {
    format!(".{}", quoted(name))
}

/// Renders the step to the item or the key that `shown` names: `[shown]`.
pub(crate) fn index_step(shown: impl fmt::Display) -> String {
    format!("[{shown}]")
}

/// Renders the path of the field `key` under `path`: `path` and then the
/// [`key_step`] to the field.
pub(crate) fn key_path(path: &str, key: &Value) -> String {
    format!("{path}{}", key_step(key))
}

/// `text` as a refusal quotes it: all of it up to 64 bytes, and of a
/// longer one its start, to the end of a character, and its length. Only
/// the start is copied, so the refusal of a text of any size is small.
pub(crate) fn quoted(text: &[u8]) -> String {
    /// The most bytes of one text of the author's that a refusal quotes.
    const QUOTED_BYTES: usize = 64;
    /// The most bytes that continue one character of UTF-8.
    const CONTINUATIONS: usize = 3;
    if text.len() <= QUOTED_BYTES {
        return String::from_utf8_lossy(text).into_owned();
    }
    // A byte of the form 10xxxxxx continues a character, so a character
    // starts at the last byte that has another form. Text with no such
    // byte in reach is not UTF-8 there, and is cut where it stands.
    let end = (QUOTED_BYTES - CONTINUATIONS..=QUOTED_BYTES)
        .rev()
        .find(|&at| text[at] & 0xC0 != 0x80)
        .unwrap_or(QUOTED_BYTES);
    format!(
        "{}... ({} bytes)",
        String::from_utf8_lossy(&text[..end]),
        text.len()
    )
}

/// Builds an empty proxy whose `__index` is `index`, whose `__newindex`
/// raises the text `refusal` builds from the refused key, and whose
/// `__metatable` is `label`, so `getmetatable` returns only the label.
///
/// A proxy whose `index` is a table is a view of that table: its `__len`
/// is the table's length, and `pairs`, `next`, and
/// [`data_of`](crate::data::data_of) read the table through it. A proxy
/// whose `index` is a function holds no table to measure or walk, so `#`
/// gives 0 and `pairs` sees nothing.
pub(crate) fn read_only_proxy(
    lua: &Lua,
    index: Value,
    refusal: impl Fn(&Value) -> String + MaybeSend + 'static,
    label: &str,
) -> mlua::Result<Table> {
    let newindex = lua.create_function(
        move |_lua, (_proxy, key, _value): (Value, Value, Value)| -> mlua::Result<()> {
            Err(mlua::Error::runtime(refusal(&key)))
        },
    )?;
    let metatable = lua.create_table()?;
    let backing = if let Value::Table(data) = &index {
        metatable.raw_set("__len", view_len(lua)?)?;
        Value::Table(data.clone())
    } else {
        Value::String(lua.create_string(label)?)
    };
    metatable.raw_set("__index", index)?;
    metatable.raw_set("__newindex", newindex)?;
    metatable.raw_set("__metatable", label)?;
    let proxy = lua.create_table()?;
    proxy.set_metatable(Some(metatable))?;
    register_view(lua, &proxy, backing)?;
    Ok(proxy)
}

/// What a table stands for once an Engine view is resolved.
pub(crate) enum Unsealed {
    /// The table that holds the data (either the backing table of a
    /// registered Engine view, or the input table itself).
    Data(Table),
    /// A registered Engine view whose data only a function can read,
    /// carrying its Engine-owned label (for example `"sys is sealed"`).
    Unreadable(String),
}

/// Reads the registered target without copying a refusal label just to
/// walk or measure the view. An unregistered table has no target.
fn view_backing(lua: &Lua, table: &Table) -> mlua::Result<Value> {
    let Value::Table(registry) = lua.named_registry_value::<Value>(VIEW_BACKING_REGISTRY)? else {
        return Ok(Value::Nil);
    };
    registry.raw_get(table)
}

/// Whether `table` is a registered Engine view proxy.
pub(crate) fn is_engine_view(lua: &Lua, table: &Table) -> mlua::Result<bool> {
    Ok(view_backing(lua, table)? != Value::Nil)
}

#[cfg(test)]
std::thread_local! {
    static LABEL_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Resolves `table` in O(1) through [`VIEW_BACKING_REGISTRY`], never calling
/// into Lua and never duck-typing author tables.
///
/// # Errors
/// Returns the `mlua` error of reading the registry table.
pub(crate) fn unseal(lua: &Lua, table: &Table) -> mlua::Result<Unsealed> {
    match view_backing(lua, table)? {
        Value::Table(data) => Ok(Unsealed::Data(data)),
        Value::String(label) => {
            #[cfg(test)]
            LABEL_COPIES.set(LABEL_COPIES.get() + 1);
            Ok(Unsealed::Unreadable(label.to_string_lossy()))
        }
        _ => Ok(Unsealed::Data(table.clone())),
    }
}

/// The shared `__len` metamethod for table-backed Engine views: looks up the
/// proxy's backing table in [`VIEW_BACKING_REGISTRY`] and returns its
/// [`listed`](crate::order::listed) length, so `#`, `table.concat`,
/// `table.unpack`, and `table.insert` measure the view deterministically
/// through one registry-cached function.
pub(crate) fn view_len(lua: &Lua) -> mlua::Result<Function> {
    if let Value::Function(cached) = lua.named_registry_value::<Value>(VIEW_LEN_REGISTRY)? {
        return Ok(cached);
    }
    let len = lua.create_function(|lua, args: MultiValue| {
        let Some(Value::Table(proxy)) = args.front() else {
            return Ok(0);
        };
        let backing = view_data(lua, proxy)?;
        crate::order::listed(&backing)
    })?;
    lua.set_named_registry_value(VIEW_LEN_REGISTRY, &len)?;
    Ok(len)
}

/// The table `table` stands for: the backing data table of a registered
/// Engine view, or `table` itself when it is not a table-backed Engine view.
///
/// # Errors
/// Returns the `mlua` error of reading the registry table.
pub(crate) fn view_data(lua: &Lua, table: &Table) -> mlua::Result<Table> {
    Ok(match view_backing(lua, table)? {
        Value::Table(data) => data,
        _ => table.clone(),
    })
}

/// An empty proxy whose metatable holds `index`, a `__pairs` that walks
/// with `step`, a `__newindex` that raises `<path> is read-only`, and that
/// text as its `__metatable`, which protects it.
pub(crate) fn read_only_walk(
    lua: &Lua,
    index: Function,
    step: Function,
    path: &str,
) -> mlua::Result<Table> {
    let label = format!("{path} is read-only");
    let pairs =
        lua.create_function(move |_, proxy: Table| Ok((step.clone(), proxy, Value::Nil)))?;
    let refusal = label.clone();
    let newindex = lua.create_function(move |_, _: MultiValue| -> mlua::Result<()> {
        Err(mlua::Error::external(refusal.clone()))
    })?;
    let meta = lua.create_table()?;
    meta.raw_set("__index", index)?;
    meta.raw_set("__pairs", pairs)?;
    meta.raw_set("__newindex", newindex)?;
    meta.raw_set("__metatable", label.as_str())?;
    let proxy = lua.create_table()?;
    proxy.set_metatable(Some(meta))?;
    register_view(lua, &proxy, Value::String(lua.create_string(&label)?))?;
    Ok(proxy)
}

/// The userdata under `key` in the registry table `registry`, or `None`
/// when the table is absent or the entry is no userdata.
///
/// # Errors
/// Returns an `mlua` error when the registry cannot be read.
pub(crate) fn registry_object(
    lua: &Lua,
    registry: &str,
    key: &str,
) -> mlua::Result<Option<AnyUserData>> {
    let objects: Option<Table> = lua.named_registry_value(registry)?;
    match objects
        .map(|objects| objects.raw_get::<Value>(key))
        .transpose()?
    {
        Some(Value::UserData(object)) => Ok(Some(object)),
        _ => Ok(None),
    }
}

/// Installs the `__newindex` refusal of a frozen userdata: assigning any
/// field raises `{label} are frozen: cannot assign field {field}`. The
/// field is a string key, or the text that Lua makes of a number key, as
/// Rust's `{:?}` shows a string, and the type name of any other key as it
/// is. Of a string that is not UTF-8, `{:?}` shows what [`quoted`] gives,
/// so its refusal does not grow with it.
pub(crate) fn add_frozen_guard<T, M: UserDataMethods<T>>(methods: &mut M, label: &'static str) {
    methods.add_meta_method(
        MetaMethod::NewIndex,
        move |lua, _, (key, _): (Value, Value)| -> mlua::Result<()> {
            let field = match lua.coerce_string(key.clone())? {
                Some(text) => match text.to_str() {
                    Ok(text) => format!("{:?}", &*text),
                    Err(_) => format!("{:?}", quoted(&text.as_bytes())),
                },
                None => key.type_name().to_owned(),
            };
            Err(mlua::Error::external(format!(
                "{label} are frozen: cannot assign field {field}"
            )))
        },
    );
}

#[cfg(test)]
mod tests {
    use std::fmt::{self, Write as _};

    use mlua::{Lua, Table, Value};

    use super::{Unsealed, key_text, read_only_proxy, read_only_walk, unseal, view_data};

    #[test]
    fn key_text_writes_valid_lua_bytes_directly_to_the_diagnostic() {
        struct Sink<'a>(&'a [u8]);

        impl fmt::Write for Sink<'_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                assert_eq!(text.as_ptr(), self.0.as_ptr());
                self.0 = &self.0[text.len()..];
                Ok(())
            }
        }

        let lua = Lua::new();
        let name = lua.create_string("é".repeat(8192)).unwrap();
        let bytes = name.as_bytes();
        let mut sink = Sink(&bytes);
        write!(sink, "{}", key_text(&Value::String(name))).unwrap();
        assert!(sink.0.is_empty());
    }

    #[test]
    fn key_text_preserves_lossy_utf8_across_adjacent_and_incomplete_sequences() {
        let lua = Lua::new();
        for first in 0..=u8::MAX {
            let bytes = [first, 0x80, 0x80, b'a', 0xff, 0xe2, 0x82];
            let key = Value::String(lua.create_string(bytes).unwrap());
            assert_eq!(
                format!("{}", key_text(&key)),
                String::from_utf8_lossy(&bytes)
            );
        }
    }

    #[test]
    fn walking_and_measuring_a_nested_seal_do_not_copy_its_label() {
        let lua = Lua::new();
        let index = lua.create_function(|_, _: Value| Ok(Value::Nil)).unwrap();
        let inner =
            read_only_proxy(&lua, Value::Function(index), |_| String::new(), "sealed").unwrap();
        let outer = read_only_proxy(&lua, Value::Table(inner), |_| String::new(), "outer").unwrap();
        super::LABEL_COPIES.set(0);
        for _ in 0..8 {
            assert_eq!(
                view_data(&lua, &outer).unwrap().to_pointer(),
                outer.to_pointer()
            );
            assert_eq!(outer.len().unwrap(), 0);
        }
        assert_eq!(super::LABEL_COPIES.get(), 0);
        assert!(matches!(
            unseal(&lua, &outer).unwrap(),
            Unsealed::Unreadable(label) if label == "sealed"
        ));
        assert_eq!(super::LABEL_COPIES.get(), 1);
    }

    #[test]
    fn registered_engine_views_unseal_by_identity_while_author_proxies_do_not() {
        let lua = Lua::new();
        let data = lua
            .load("return { secret = 42 }")
            .eval::<Table>()
            .expect("data table builds");
        let engine_view = read_only_proxy(
            &lua,
            Value::Table(data.clone()),
            |_| "read-only".to_owned(),
            "test view",
        )
        .expect("engine view builds");
        // Wrapping an existing Engine view flattens directly to the backing data.
        let nested_view = read_only_proxy(
            &lua,
            Value::Table(engine_view.clone()),
            |_| "read-only".to_owned(),
            "nested view",
        )
        .expect("nested engine view builds");
        // Function-backed views unseal as Unreadable with their Engine label.
        let fn_index = lua.create_function(|_, _: Value| Ok(Value::Nil)).unwrap();
        let fn_step = lua
            .create_function(|_, _: Value| Ok((Value::Nil, Value::Nil)))
            .unwrap();
        let unreadable_proxy = read_only_proxy(
            &lua,
            Value::Function(fn_index.clone()),
            |_| "read-only".to_owned(),
            "sys is sealed",
        )
        .expect("unreadable proxy builds");
        let unreadable_walk =
            read_only_walk(&lua, fn_index, fn_step, "tools.packs").expect("walk proxy builds");
        // A hand-built author proxy with `__index` and `__metatable` is NOT duck-typed.
        let author_proxy = lua
            .load("return setmetatable({}, { __index = { secret = 99 }, __metatable = 'fake' })")
            .eval::<Table>()
            .expect("author proxy builds");

        assert_eq!(
            view_data(&lua, &engine_view).unwrap().to_pointer(),
            data.to_pointer()
        );
        assert_eq!(
            view_data(&lua, &nested_view).unwrap().to_pointer(),
            data.to_pointer()
        );
        assert_eq!(
            view_data(&lua, &author_proxy).unwrap().to_pointer(),
            author_proxy.to_pointer(),
            "hand-built author proxy must not be duck-typed as an Engine view"
        );
        assert!(matches!(
            unseal(&lua, &unreadable_proxy).unwrap(),
            Unsealed::Unreadable(label) if label == "sys is sealed"
        ));
        assert!(matches!(
            unseal(&lua, &unreadable_walk).unwrap(),
            Unsealed::Unreadable(label) if label == "tools.packs is read-only"
        ));
    }
}
