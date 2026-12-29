//! Native Lua prelude bindings installing the `urls` table (`parse`,
//! `serialize`, `validate`, `is_public_web`, `normalize`, `canonical`,
//! `dedup`, `resolve`, `extract`) via [`LuaPrelude`].

use runvil_plugin_sdk::{LuaError, LuaKind, LuaPrelude, LuaValue};

use crate::model::{QueryParam, UrlParts};
use crate::ops::{
    DedupOpts, ExtractOpts, canonicalize_url, dedup_urls, extract_urls, is_public_web_url,
    normalize_url, resolve_url, validate_url,
};
use crate::parse::parse_url;
use crate::serialize::serialize_url;

#[cfg(test)]
#[path = "lua-tests.rs"]
mod tests;

/// Installs the `urls` global table onto the Pack's prelude environment `env`.
///
/// # Errors
/// Returns [`LuaError`] if creating the table or any of its functions fails.
pub(crate) fn install<'a>(lua: &LuaPrelude<'a>, env: LuaValue<'a>) -> Result<(), LuaError> {
    let table = lua.new_table(0, 9, false)?;
    lua.set_field(table, "parse", lua.new_function("urls.parse", lua_parse)?)?;
    lua.set_field(
        table,
        "serialize",
        lua.new_function("urls.serialize", lua_serialize)?,
    )?;
    lua.set_field(
        table,
        "validate",
        lua.new_function("urls.validate", lua_validate)?,
    )?;
    lua.set_field(
        table,
        "is_public_web",
        lua.new_function("urls.is_public_web", lua_is_public_web)?,
    )?;
    lua.set_field(
        table,
        "normalize",
        lua.new_function("urls.normalize", lua_normalize)?,
    )?;
    lua.set_field(
        table,
        "canonical",
        lua.new_function("urls.canonical", lua_canonical)?,
    )?;
    lua.set_field(table, "dedup", lua.new_function("urls.dedup", lua_dedup)?)?;
    lua.set_field(
        table,
        "resolve",
        lua.new_function("urls.resolve", lua_resolve)?,
    )?;
    lua.set_field(
        table,
        "extract",
        lua.new_function("urls.extract", lua_extract)?,
    )?;
    lua.set_field(env, "urls", table)
}

/// `urls.parse(input)` -> `table` or `nil, err`.
fn lua_parse<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let input = require_string(lua, args, 0, "urls.parse", "input")?;
    match parse_url(&input) {
        Ok(parts) => Ok(vec![parts_to_lua(lua, &parts)?]),
        Err(err) => Ok(vec![LuaValue::nil(), lua.new_string(err.message())?]),
    }
}

/// `urls.serialize(tbl)` -> `string`.
fn lua_serialize<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let tbl = require_table(args, 0, "urls.serialize", "table")?;
    let parts = lua_to_parts(lua, tbl)?;
    let out = serialize_url(&parts)
        .map_err(|err| LuaError::new(format!("urls.serialize: {}", err.message())))?;
    Ok(vec![lua.new_string(out)?])
}

/// `urls.validate(input)` -> `true` or `false, err`.
fn lua_validate<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let input = require_string(lua, args, 0, "urls.validate", "input")?;
    match validate_url(&input) {
        Ok(()) => Ok(vec![LuaValue::boolean(true)]),
        Err(err) => Ok(vec![
            LuaValue::boolean(false),
            lua.new_string(err.message())?,
        ]),
    }
}

/// `urls.is_public_web(input)` -> `true` or `false, err`.
fn lua_is_public_web<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let input = require_string(lua, args, 0, "urls.is_public_web", "input")?;
    match is_public_web_url(&input) {
        Ok(()) => Ok(vec![LuaValue::boolean(true)]),
        Err(err) => Ok(vec![
            LuaValue::boolean(false),
            lua.new_string(err.message())?,
        ]),
    }
}

/// `urls.normalize(input)` -> `string` or `nil, err`.
fn lua_normalize<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let input = require_string(lua, args, 0, "urls.normalize", "input")?;
    match normalize_url(&input) {
        Ok(out) => Ok(vec![lua.new_string(out)?]),
        Err(err) => Ok(vec![LuaValue::nil(), lua.new_string(err.message())?]),
    }
}

/// `urls.canonical(input)` -> `string` or `nil, err`.
fn lua_canonical<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let input = require_string(lua, args, 0, "urls.canonical", "input")?;
    match canonicalize_url(&input) {
        Ok(out) => Ok(vec![lua.new_string(out)?]),
        Err(err) => Ok(vec![LuaValue::nil(), lua.new_string(err.message())?]),
    }
}

/// `urls.dedup(list [, opts])` -> `string[]` or `nil, err`.
fn lua_dedup<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let list_val = require_table(args, 0, "urls.dedup", "list")?;
    let inputs = read_string_sequence(lua, list_val, "urls.dedup", "list")?;
    let opts = read_dedup_opts(lua, args)?;

    match dedup_urls(&inputs, opts) {
        Ok(urls) => {
            let out_hint = u32::try_from(urls.len()).unwrap_or(u32::MAX);
            let out = lua.new_table(out_hint, 0, true)?;
            for (idx, url) in urls.into_iter().enumerate() {
                let lua_idx = i64::try_from(idx + 1)
                    .map_err(|_| LuaError::new("urls.dedup: too many URLs"))?;
                lua.set(out, LuaValue::integer(lua_idx), lua.new_string(url)?)?;
            }
            Ok(vec![out])
        }
        Err(err) => Ok(vec![LuaValue::nil(), lua.new_string(err.message())?]),
    }
}

/// `urls.resolve(base, ref)` -> `string` or `nil, err`.
fn lua_resolve<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let base = require_string(lua, args, 0, "urls.resolve", "base")?;
    let reference = require_string(lua, args, 1, "urls.resolve", "ref")?;
    match resolve_url(&base, &reference) {
        Ok(out) => Ok(vec![lua.new_string(out)?]),
        Err(err) => Ok(vec![LuaValue::nil(), lua.new_string(err.message())?]),
    }
}

/// `urls.extract(text [, opts])` -> `string[], string`.
fn lua_extract<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    let input = require_utf8_string_arg(lua, args, 0, "urls.extract", "text")?;
    let opts = read_extract_opts(lua, args)?;
    let result = extract_urls(&input, &opts);

    let out_hint = u32::try_from(result.found.len()).unwrap_or(u32::MAX);
    let found = lua.new_table(out_hint, 0, true)?;
    for (idx, url) in result.found.into_iter().enumerate() {
        let lua_idx =
            i64::try_from(idx + 1).map_err(|_| LuaError::new("urls.extract: too many URLs"))?;
        lua.set(found, LuaValue::integer(lua_idx), lua.new_string(url)?)?;
    }
    let rewritten = lua.new_string(result.rewritten)?;
    Ok(vec![found, rewritten])
}

/// Converts [`UrlParts`] into a plain Lua data table.
fn parts_to_lua<'a>(lua: &LuaPrelude<'a>, parts: &UrlParts) -> Result<LuaValue<'a>, LuaError> {
    let tbl = lua.new_table(0, 10, false)?;
    if let Some(scheme) = &parts.scheme {
        lua.set_field(tbl, "scheme", lua.new_string(scheme)?)?;
    }
    if let Some(username) = &parts.username {
        lua.set_field(tbl, "username", lua.new_string(username)?)?;
    }
    if let Some(password) = &parts.password {
        lua.set_field(tbl, "password", lua.new_string(password)?)?;
    }
    if let Some(host) = &parts.host {
        lua.set_field(tbl, "host", lua.new_string(host)?)?;
        if parts.host_is_reg_name {
            lua.set_field(tbl, "host_is_reg_name", LuaValue::boolean(true))?;
        }
    }
    if let Some(port) = parts.port {
        lua.set_field(tbl, "port", LuaValue::integer(i64::from(port)))?;
    }
    lua.set_field(tbl, "path_absolute", LuaValue::boolean(parts.path_absolute))?;

    let seg_hint = u32::try_from(parts.segments.len()).unwrap_or(u32::MAX);
    let segments = lua.new_table(seg_hint, 0, true)?;
    for (idx, seg) in parts.segments.iter().enumerate() {
        let lua_idx = i64::try_from(idx + 1)
            .map_err(|_| LuaError::new("urls.parse: too many path segments"))?;
        lua.set(segments, LuaValue::integer(lua_idx), lua.new_string(seg)?)?;
    }
    lua.set_field(tbl, "segments", segments)?;

    if let Some(params) = &parts.params {
        let param_hint = u32::try_from(params.len()).unwrap_or(u32::MAX);
        let list = lua.new_table(param_hint, 0, true)?;
        for (idx, param) in params.iter().enumerate() {
            let entry = lua.new_table(0, 2, false)?;
            lua.set_field(entry, "key", lua.new_string(&param.key)?)?;
            if let Some(value) = &param.value {
                lua.set_field(entry, "value", lua.new_string(value)?)?;
            }
            let lua_idx = i64::try_from(idx + 1)
                .map_err(|_| LuaError::new("urls.parse: too many query params"))?;
            lua.set(list, LuaValue::integer(lua_idx), entry)?;
        }
        lua.set_field(tbl, "params", list)?;
    }

    if let Some(fragment) = &parts.fragment {
        lua.set_field(tbl, "fragment", lua.new_string(fragment)?)?;
    }

    Ok(tbl)
}

/// Converts a plain Lua table into [`UrlParts`], rejecting unknown keys and
/// invalid field types.
fn lua_to_parts<'a>(lua: &LuaPrelude<'a>, tbl: LuaValue<'a>) -> Result<UrlParts, LuaError> {
    let mut parts = UrlParts::default();
    let mut path_absolute: Option<bool> = None;

    let iter = lua.iter_begin(tbl)?;
    while let Some((key, value)) = lua.iter_next(iter)? {
        if key.kind() != LuaKind::String {
            return Err(LuaError::new(format!(
                "urls.serialize: table keys must be strings, got {}",
                key.kind().type_name()
            )));
        }
        let name = lua.string_str(key)?;
        match name.as_str() {
            "scheme" => parts.scheme = Some(expect_string(lua, value, "scheme")?),
            "username" => parts.username = Some(expect_string(lua, value, "username")?),
            "password" => parts.password = Some(expect_string(lua, value, "password")?),
            "host" => parts.host = Some(expect_string(lua, value, "host")?),
            "host_is_reg_name" => parts.host_is_reg_name = expect_bool(value, "host_is_reg_name")?,
            "port" => parts.port = Some(expect_port(value)?),
            "path_absolute" => path_absolute = Some(expect_bool(value, "path_absolute")?),
            "segments" => parts.segments = read_segments(lua, value)?,
            "params" => parts.params = Some(read_params(lua, value)?),
            "fragment" => parts.fragment = Some(expect_string(lua, value, "fragment")?),
            other => {
                return Err(LuaError::new(format!(
                    "urls.serialize: unknown field {other:?}"
                )));
            }
        }
    }

    parts.path_absolute =
        path_absolute.unwrap_or_else(|| parts.host.is_some() && !parts.segments.is_empty());
    Ok(parts)
}

/// Reads a sequential list of string path segments from `value`.
fn read_segments<'a>(lua: &LuaPrelude<'a>, value: LuaValue<'a>) -> Result<Vec<String>, LuaError> {
    read_string_sequence(lua, value, "urls.serialize", "segments")
}

/// Reads a sequential list (`1..=len` with no holes) of UTF-8 strings from `value`.
fn read_string_sequence<'a>(
    lua: &LuaPrelude<'a>,
    value: LuaValue<'a>,
    who: &str,
    field: &str,
) -> Result<Vec<String>, LuaError> {
    if value.kind() != LuaKind::Table {
        return Err(LuaError::new(format!(
            "{who}: expected table for {field}, got {}",
            value.kind().type_name()
        )));
    }
    let len = lua.raw_len(value)?;
    let count = usize::try_from(len)
        .map_err(|_| LuaError::new(format!("{who}: {field} length is negative")))?;

    let mut seen = 0_usize;
    let iter = lua.iter_begin(value)?;
    while let Some((k, _)) = lua.iter_next(iter)? {
        let Some(idx) = k.as_integer() else {
            return Err(LuaError::new(format!(
                "{who}: {field} must be a sequence with integer keys"
            )));
        };
        if idx < 1 || idx > len {
            return Err(LuaError::new(format!(
                "{who}: {field} key {idx} is out of sequence range 1..={len}"
            )));
        }
        seen += 1;
    }
    if seen != count {
        return Err(LuaError::new(format!("{who}: {field} must not have holes")));
    }

    let elem_label = format!("{field} element");
    let mut out = Vec::with_capacity(count);
    for idx in 1..=len {
        let item = lua.raw_get(value, LuaValue::integer(idx))?;
        out.push(expect_string_for(lua, item, who, &elem_label)?);
    }
    Ok(out)
}

/// Reads optional `opts` (arg 1) for `urls.dedup(list [, opts])`.
fn read_dedup_opts<'a>(lua: &LuaPrelude<'a>, args: &[LuaValue<'a>]) -> Result<DedupOpts, LuaError> {
    let mut opts = DedupOpts::default();
    let Some(&val) = args.get(1) else {
        return Ok(opts);
    };
    match val.kind() {
        LuaKind::Nil => Ok(opts),
        LuaKind::Boolean => {
            opts.canonicalize = val.as_boolean().unwrap_or(true);
            Ok(opts)
        }
        LuaKind::Table => {
            let iter = lua.iter_begin(val)?;
            while let Some((key, field_val)) = lua.iter_next(iter)? {
                if key.kind() != LuaKind::String {
                    return Err(LuaError::new(format!(
                        "urls.dedup: opts keys must be strings, got {}",
                        key.kind().type_name()
                    )));
                }
                let name = lua.string_str(key)?;
                match name.as_str() {
                    "canonicalize" => {
                        opts.canonicalize =
                            expect_bool_for(field_val, "urls.dedup", "opts.canonicalize")?;
                    }
                    "drop_invalid" => {
                        opts.drop_invalid =
                            expect_bool_for(field_val, "urls.dedup", "opts.drop_invalid")?;
                    }
                    "public_only" => {
                        opts.public_only =
                            expect_bool_for(field_val, "urls.dedup", "opts.public_only")?;
                    }
                    other => {
                        return Err(LuaError::new(format!(
                            "urls.dedup: unknown option {other:?}"
                        )));
                    }
                }
            }
            Ok(opts)
        }
        kind => Err(LuaError::new(format!(
            "urls.dedup: expected boolean or table for opts, got {}",
            kind.type_name()
        ))),
    }
}

/// Reads a sequential list of `{ key = string, value = string? }` param tables.
fn read_params<'a>(lua: &LuaPrelude<'a>, value: LuaValue<'a>) -> Result<Vec<QueryParam>, LuaError> {
    if value.kind() != LuaKind::Table {
        return Err(LuaError::new(format!(
            "urls.serialize: expected table for params, got {}",
            value.kind().type_name()
        )));
    }
    let len = lua.raw_len(value)?;
    let count = usize::try_from(len)
        .map_err(|_| LuaError::new("urls.serialize: params length is negative"))?;

    let mut seen = 0_usize;
    let iter = lua.iter_begin(value)?;
    while let Some((k, _)) = lua.iter_next(iter)? {
        let Some(idx) = k.as_integer() else {
            return Err(LuaError::new(
                "urls.serialize: params must be a sequence with integer keys",
            ));
        };
        if idx < 1 || idx > len {
            return Err(LuaError::new(format!(
                "urls.serialize: params key {idx} is out of sequence range 1..={len}"
            )));
        }
        seen += 1;
    }
    if seen != count {
        return Err(LuaError::new("urls.serialize: params must not have holes"));
    }

    let mut out = Vec::with_capacity(count);
    for idx in 1..=len {
        let item = lua.raw_get(value, LuaValue::integer(idx))?;
        out.push(read_param_entry(lua, item)?);
    }
    Ok(out)
}

/// Reads one `{ key = string, value = string? }` entry from `params`.
fn read_param_entry<'a>(lua: &LuaPrelude<'a>, entry: LuaValue<'a>) -> Result<QueryParam, LuaError> {
    if entry.kind() != LuaKind::Table {
        return Err(LuaError::new(format!(
            "urls.serialize: expected table for params element, got {}",
            entry.kind().type_name()
        )));
    }
    let mut key: Option<String> = None;
    let mut value: Option<String> = None;

    let iter = lua.iter_begin(entry)?;
    while let Some((k, v)) = lua.iter_next(iter)? {
        if k.kind() != LuaKind::String {
            return Err(LuaError::new(
                "urls.serialize: params entry keys must be strings",
            ));
        }
        match lua.string_str(k)?.as_str() {
            "key" => key = Some(expect_string(lua, v, "params.key")?),
            "value" => value = Some(expect_string(lua, v, "params.value")?),
            other => {
                return Err(LuaError::new(format!(
                    "urls.serialize: unknown params entry field {other:?}"
                )));
            }
        }
    }

    let key = key.ok_or_else(|| LuaError::new("urls.serialize: params entry missing key"))?;
    Ok(QueryParam { key, value })
}

/// Reads optional `opts` (arg 1) for `urls.extract(text [, opts])`.
fn read_extract_opts<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<ExtractOpts, LuaError> {
    let mut opts = ExtractOpts::default();
    let Some(&val) = args.get(1) else {
        return Ok(opts);
    };
    match val.kind() {
        LuaKind::Nil => Ok(opts),
        LuaKind::Table => {
            let iter = lua.iter_begin(val)?;
            while let Some((key, field_val)) = lua.iter_next(iter)? {
                if key.kind() != LuaKind::String {
                    return Err(LuaError::new(format!(
                        "urls.extract: opts keys must be strings, got {}",
                        key.kind().type_name()
                    )));
                }
                let name = lua
                    .string_str(key)
                    .map_err(|err| LuaError::new(format!("urls.extract: {err}")))?;
                match name.as_str() {
                    "canonicalize" => {
                        opts.canonicalize =
                            expect_bool_for(field_val, "urls.extract", "opts.canonicalize")?;
                    }
                    "dedup" => {
                        opts.dedup = expect_bool_for(field_val, "urls.extract", "opts.dedup")?;
                    }
                    "public_only" => {
                        opts.public_only =
                            expect_bool_for(field_val, "urls.extract", "opts.public_only")?;
                    }
                    "placeholder" => {
                        opts.placeholder = expect_utf8_string_for(
                            lua,
                            field_val,
                            "urls.extract",
                            "opts.placeholder",
                        )?;
                    }
                    "strip_markdown_links" => {
                        opts.strip_markdown_links = expect_bool_for(
                            field_val,
                            "urls.extract",
                            "opts.strip_markdown_links",
                        )?;
                    }
                    other => {
                        return Err(LuaError::new(format!(
                            "urls.extract: unknown option {other:?}"
                        )));
                    }
                }
            }
            if opts.strip_markdown_links && !opts.placeholder.is_empty() {
                return Err(LuaError::new(
                    "urls.extract: strip_markdown_links cannot be combined with a non-empty placeholder",
                ));
            }
            Ok(opts)
        }
        kind => Err(LuaError::new(format!(
            "urls.extract: expected table for opts, got {}",
            kind.type_name()
        ))),
    }
}

/// Requires argument `index` to be a UTF-8 string.
fn require_string<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
    index: usize,
    who: &str,
    param: &str,
) -> Result<String, LuaError> {
    let val = args.get(index).copied().unwrap_or_else(LuaValue::nil);
    if val.kind() != LuaKind::String {
        return Err(LuaError::new(format!(
            "{who}: expected string for {param}, got {}",
            val.kind().type_name()
        )));
    }
    lua.string_str(val)
}

/// Requires argument `index` to be a UTF-8 string, prefixing decode errors with `who`.
fn require_utf8_string_arg<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
    index: usize,
    who: &str,
    param: &str,
) -> Result<String, LuaError> {
    let val = args.get(index).copied().unwrap_or_else(LuaValue::nil);
    expect_utf8_string_for(lua, val, who, param)
}

/// Requires argument `index` to be a table.
fn require_table<'a>(
    args: &[LuaValue<'a>],
    index: usize,
    who: &str,
    param: &str,
) -> Result<LuaValue<'a>, LuaError> {
    let val = args.get(index).copied().unwrap_or_else(LuaValue::nil);
    if val.kind() != LuaKind::Table {
        return Err(LuaError::new(format!(
            "{who}: expected table for {param}, got {}",
            val.kind().type_name()
        )));
    }
    Ok(val)
}

/// Requires `value` to be a UTF-8 string for `urls.serialize`.
fn expect_string<'a>(
    lua: &LuaPrelude<'a>,
    value: LuaValue<'a>,
    field: &str,
) -> Result<String, LuaError> {
    expect_string_for(lua, value, "urls.serialize", field)
}

/// Requires `value` to be a UTF-8 string, attributing errors to `who`.
fn expect_string_for<'a>(
    lua: &LuaPrelude<'a>,
    value: LuaValue<'a>,
    who: &str,
    field: &str,
) -> Result<String, LuaError> {
    if value.kind() != LuaKind::String {
        return Err(LuaError::new(format!(
            "{who}: expected string for {field}, got {}",
            value.kind().type_name()
        )));
    }
    lua.string_str(value)
}

/// Requires `value` to be a UTF-8 string, prefixing both type and UTF-8 decode
/// errors with `who`.
fn expect_utf8_string_for<'a>(
    lua: &LuaPrelude<'a>,
    value: LuaValue<'a>,
    who: &str,
    field: &str,
) -> Result<String, LuaError> {
    if value.kind() != LuaKind::String {
        return Err(LuaError::new(format!(
            "{who}: expected string for {field}, got {}",
            value.kind().type_name()
        )));
    }
    lua.string_str(value)
        .map_err(|err| LuaError::new(format!("{who}: {err}")))
}

/// Requires `value` to be a boolean for `urls.serialize`.
fn expect_bool(value: LuaValue<'_>, field: &str) -> Result<bool, LuaError> {
    expect_bool_for(value, "urls.serialize", field)
}

/// Requires `value` to be a boolean, attributing errors to `who`.
fn expect_bool_for(value: LuaValue<'_>, who: &str, field: &str) -> Result<bool, LuaError> {
    value.as_boolean().ok_or_else(|| {
        LuaError::new(format!(
            "{who}: expected boolean for {field}, got {}",
            value.kind().type_name()
        ))
    })
}

/// Requires `value` to be an integer port in `0..=65535`.
fn expect_port(value: LuaValue<'_>) -> Result<u16, LuaError> {
    let Some(n) = value.as_integer() else {
        return Err(LuaError::new(format!(
            "urls.serialize: expected integer for port, got {}",
            value.kind().type_name()
        )));
    };
    u16::try_from(n).map_err(|_| {
        LuaError::new(format!(
            "urls.serialize: port {n} is out of range 0..=65535"
        ))
    })
}
