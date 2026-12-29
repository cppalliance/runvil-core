//! End-to-end tests of `UrlsPack::open` and all nine `urls.*` functions
//! through an in-memory `RvLua` fake.

#![expect(
    unsafe_code,
    reason = "in-memory RvLua fake for testing Pack::open without a Harness"
)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::{ptr, slice};

use runvil_plugin_sdk::sys::{
    RV_BOOLEAN, RV_ERR_LUA, RV_ERR_MISUSE, RV_ERR_TYPE, RV_ERR_UNSUPPORTED, RV_FUNCTION,
    RV_INTEGER, RV_NIL, RV_OK, RV_STRING, RV_TABLE, RV_TABLE_LIST, RvBytes, RvCx, RvDrop,
    RvFunction, RvFunctionInfo, RvIter, RvLua, RvMark, RvStatus, RvStr, RvUserdataType, RvValue,
};
use runvil_plugin_sdk::{LuaPrelude, Pack};

use crate::UrlsPack;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Int(i64),
    Str(String),
}

struct Table {
    is_list: bool,
    entries: BTreeMap<Key, RvValue>,
}

struct Func {
    call: RvFunction,
    drop_fn: Option<RvDrop>,
    data: *mut c_void,
}

impl Drop for Func {
    fn drop(&mut self) {
        if let Some(drop_fn) = self.drop_fn {
            // SAFETY: `self.data` was passed to `new_function` with `drop_fn`.
            unsafe { drop_fn(self.data) };
        }
    }
}

struct IterState {
    items: Vec<(RvValue, RvValue)>,
    pos: usize,
}

#[derive(Default)]
struct FakeVm {
    strings: Vec<Vec<u8>>,
    tables: Vec<Table>,
    funcs: Vec<Func>,
    iters: Vec<IterState>,
    returns: Vec<RvValue>,
    error: Option<String>,
}

thread_local! {
    static VM: RefCell<FakeVm> = RefCell::new(FakeVm::default());
}

fn with_vm<R>(f: impl FnOnce(&mut FakeVm) -> R) -> R {
    VM.with(|cell| f(&mut cell.borrow_mut()))
}

fn val(kind: u32, payload: u64) -> RvValue {
    RvValue {
        kind,
        reserved: 0,
        payload,
    }
}

unsafe fn read_str(s: RvStr) -> String {
    if s.ptr.is_null() || s.len == 0 {
        return String::new();
    }
    // SAFETY: test caller passes valid UTF-8 `RvStr`.
    let bytes = unsafe { slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) };
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn key_of(vm: &FakeVm, raw: RvValue) -> Result<Key, RvStatus> {
    match raw.kind {
        RV_INTEGER => Ok(Key::Int(raw.payload.cast_signed())),
        RV_STRING => {
            let idx = usize::try_from(raw.payload).map_err(|_| RV_ERR_MISUSE)?;
            let bytes = vm.strings.get(idx).ok_or(RV_ERR_MISUSE)?;
            Ok(Key::Str(String::from_utf8(bytes.clone()).unwrap()))
        }
        _ => Err(RV_ERR_TYPE),
    }
}

unsafe extern "C" fn fake_raise(_cx: RvCx, message: RvStr) -> RvStatus {
    // SAFETY: `message` is a valid `RvStr`.
    let msg = unsafe { read_str(message) };
    with_vm(|vm| vm.error = Some(msg));
    RV_OK
}

unsafe extern "C" fn fake_error_message(_cx: RvCx, out: *mut RvStr) -> RvStatus {
    with_vm(|vm| {
        if let Some(msg) = &vm.error {
            // SAFETY: `out` is writable and `msg` stays alive in `vm`.
            unsafe {
                *out = RvStr {
                    ptr: msg.as_ptr().cast(),
                    len: msg.len(),
                };
            }
        }
    });
    RV_OK
}

unsafe extern "C" fn fake_clear_error(_cx: RvCx) -> RvStatus {
    with_vm(|vm| vm.error = None);
    RV_OK
}

unsafe extern "C" fn fake_check_cancel(_cx: RvCx) -> RvStatus {
    RV_OK
}

unsafe extern "C" fn fake_mark(_cx: RvCx, out: *mut RvMark) -> RvStatus {
    // SAFETY: `out` is writable.
    unsafe { *out = RvMark { bits: 0 } };
    RV_OK
}

unsafe extern "C" fn fake_release_to(_cx: RvCx, _mark: RvMark) -> RvStatus {
    RV_OK
}

unsafe extern "C" fn fake_new_string(_cx: RvCx, bytes: RvBytes, out: *mut RvValue) -> RvStatus {
    let slice = if bytes.ptr.is_null() || bytes.len == 0 {
        &[]
    } else {
        // SAFETY: `bytes` is valid for `bytes.len` bytes.
        unsafe { slice::from_raw_parts(bytes.ptr, bytes.len) }
    };
    let handle = with_vm(|vm| {
        let id = vm.strings.len() as u64;
        vm.strings.push(slice.to_vec());
        val(RV_STRING, id)
    });
    // SAFETY: `out` is writable.
    unsafe { *out = handle };
    RV_OK
}

unsafe extern "C" fn fake_string_bytes(_cx: RvCx, string: RvValue, out: *mut RvBytes) -> RvStatus {
    if string.kind != RV_STRING {
        return RV_ERR_TYPE;
    }
    with_vm(|vm| {
        let idx = usize::try_from(string.payload).unwrap();
        let bytes = &vm.strings[idx];
        // SAFETY: `out` is writable and `bytes` stays pinned in `vm`.
        unsafe {
            *out = RvBytes {
                ptr: bytes.as_ptr(),
                len: bytes.len(),
            };
        }
    });
    RV_OK
}

unsafe extern "C" fn fake_new_table(
    _cx: RvCx,
    _list_hint: u32,
    _field_hint: u32,
    flags: u32,
    out: *mut RvValue,
) -> RvStatus {
    let handle = with_vm(|vm| {
        let id = vm.tables.len() as u64;
        vm.tables.push(Table {
            is_list: (flags & RV_TABLE_LIST) != 0,
            entries: BTreeMap::new(),
        });
        val(RV_TABLE, id)
    });
    // SAFETY: `out` is writable.
    unsafe { *out = handle };
    RV_OK
}

unsafe extern "C" fn fake_mark_list(_cx: RvCx, table: RvValue) -> RvStatus {
    if table.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    with_vm(|vm| {
        let idx = usize::try_from(table.payload).unwrap();
        vm.tables[idx].is_list = true;
    });
    RV_OK
}

unsafe extern "C" fn fake_is_list(_cx: RvCx, value: RvValue, out: *mut u32) -> RvStatus {
    let flag = if value.kind == RV_TABLE {
        with_vm(|vm| u32::from(vm.tables[usize::try_from(value.payload).unwrap()].is_list))
    } else {
        0
    };
    // SAFETY: `out` is writable.
    unsafe { *out = flag };
    RV_OK
}

unsafe extern "C" fn fake_get(
    _cx: RvCx,
    object: RvValue,
    key: RvValue,
    out: *mut RvValue,
) -> RvStatus {
    if object.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    with_vm(|vm| {
        let Ok(k) = key_of(vm, key) else {
            return RV_ERR_TYPE;
        };
        let idx = usize::try_from(object.payload).unwrap();
        let found = vm.tables[idx]
            .entries
            .get(&k)
            .copied()
            .unwrap_or_else(|| val(RV_NIL, 0));
        // SAFETY: `out` is writable.
        unsafe { *out = found };
        RV_OK
    })
}

unsafe extern "C" fn fake_get_field(
    _cx: RvCx,
    object: RvValue,
    name: RvStr,
    out: *mut RvValue,
) -> RvStatus {
    if object.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    // SAFETY: `name` is a valid `RvStr`.
    let name = unsafe { read_str(name) };
    with_vm(|vm| {
        let idx = usize::try_from(object.payload).unwrap();
        let found = vm.tables[idx]
            .entries
            .get(&Key::Str(name))
            .copied()
            .unwrap_or_else(|| val(RV_NIL, 0));
        // SAFETY: `out` is writable.
        unsafe { *out = found };
        RV_OK
    })
}

unsafe extern "C" fn fake_set(
    _cx: RvCx,
    object: RvValue,
    key: RvValue,
    value: RvValue,
) -> RvStatus {
    if object.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    with_vm(|vm| {
        let Ok(k) = key_of(vm, key) else {
            return RV_ERR_TYPE;
        };
        let idx = usize::try_from(object.payload).unwrap();
        if value.kind == RV_NIL {
            vm.tables[idx].entries.remove(&k);
        } else {
            vm.tables[idx].entries.insert(k, value);
        }
        RV_OK
    })
}

unsafe extern "C" fn fake_set_field(
    _cx: RvCx,
    object: RvValue,
    name: RvStr,
    value: RvValue,
) -> RvStatus {
    if object.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    // SAFETY: `name` is a valid `RvStr`.
    let name = unsafe { read_str(name) };
    with_vm(|vm| {
        let idx = usize::try_from(object.payload).unwrap();
        if value.kind == RV_NIL {
            vm.tables[idx].entries.remove(&Key::Str(name));
        } else {
            vm.tables[idx].entries.insert(Key::Str(name), value);
        }
        RV_OK
    })
}

unsafe extern "C" fn fake_raw_len(_cx: RvCx, table: RvValue, out: *mut i64) -> RvStatus {
    if table.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    let len = with_vm(|vm| {
        let entries = &vm.tables[usize::try_from(table.payload).unwrap()].entries;
        let mut n = 0_i64;
        while entries.contains_key(&Key::Int(n + 1)) {
            n += 1;
        }
        n
    });
    // SAFETY: `out` is writable.
    unsafe { *out = len };
    RV_OK
}

unsafe extern "C" fn fake_iter_begin(_cx: RvCx, table: RvValue, out: *mut RvIter) -> RvStatus {
    if table.kind != RV_TABLE {
        return RV_ERR_TYPE;
    }
    let id = with_vm(|vm| {
        let entries: Vec<(Key, RvValue)> = vm.tables[usize::try_from(table.payload).unwrap()]
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut items = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            let kv = match k {
                Key::Int(n) => val(RV_INTEGER, n.cast_unsigned()),
                Key::Str(s) => {
                    let sid = vm.strings.len() as u64;
                    vm.strings.push(s.into_bytes());
                    val(RV_STRING, sid)
                }
            };
            items.push((kv, v));
        }
        let id = vm.iters.len() as u64;
        vm.iters.push(IterState { items, pos: 0 });
        id
    });
    // SAFETY: `out` is writable.
    unsafe { *out = RvIter { bits: id } };
    RV_OK
}

unsafe extern "C" fn fake_iter_next(
    _cx: RvCx,
    iter: RvIter,
    key: *mut RvValue,
    value: *mut RvValue,
    done: *mut u32,
) -> RvStatus {
    with_vm(|vm| {
        let st = &mut vm.iters[usize::try_from(iter.bits).unwrap()];
        if let Some(&(k, v)) = st.items.get(st.pos) {
            st.pos += 1;
            // SAFETY: out pointers are writable.
            unsafe {
                *key = k;
                *value = v;
                *done = 0;
            }
        } else {
            // SAFETY: out pointers are writable.
            unsafe {
                *key = val(RV_NIL, 0);
                *value = val(RV_NIL, 0);
                *done = 1;
            }
        }
    });
    RV_OK
}

unsafe extern "C" fn fake_new_function(
    _cx: RvCx,
    info: *const RvFunctionInfo,
    data: *mut c_void,
    out: *mut RvValue,
) -> RvStatus {
    // SAFETY: `info` is valid for this call.
    let info = unsafe { &*info };
    let handle = with_vm(|vm| {
        let id = vm.funcs.len() as u64;
        vm.funcs.push(Func {
            call: info.call,
            drop_fn: info.drop_fn,
            data,
        });
        val(RV_FUNCTION, id)
    });
    // SAFETY: `out` is writable.
    unsafe { *out = handle };
    RV_OK
}

unsafe extern "C" fn fake_return_values(
    _cx: RvCx,
    values: *const RvValue,
    count: usize,
) -> RvStatus {
    let slice = if values.is_null() || count == 0 {
        &[]
    } else {
        // SAFETY: `values` points to `count` valid `RvValue`s.
        unsafe { slice::from_raw_parts(values, count) }
    };
    with_vm(|vm| {
        vm.returns = slice.to_vec();
    });
    RV_OK
}

unsafe extern "C" fn stub_set_metatable(_cx: RvCx, _t: RvValue, _m: RvValue) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_raw_equal(_cx: RvCx, _a: RvValue, _b: RvValue, _o: *mut u32) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_call(
    _cx: RvCx,
    _c: RvValue,
    _a: *const RvValue,
    _na: usize,
    _r: *mut RvValue,
    _nr: usize,
) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_new_ud(
    _cx: RvCx,
    _ty: *const RvUserdataType,
    _d: *mut c_void,
    _o: *mut RvValue,
) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_ud_data(
    _cx: RvCx,
    _v: RvValue,
    _ty: *const RvUserdataType,
    _o: *mut *mut c_void,
) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_get_uv(
    _cx: RvCx,
    _v: RvValue,
    _ty: *const RvUserdataType,
    _i: u32,
    _o: *mut RvValue,
) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_set_uv(
    _cx: RvCx,
    _v: RvValue,
    _ty: *const RvUserdataType,
    _i: u32,
    _item: RvValue,
) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_from_json(_cx: RvCx, _w: RvStr, _j: RvStr, _o: *mut RvValue) -> RvStatus {
    RV_ERR_UNSUPPORTED
}
unsafe extern "C" fn stub_to_json(_cx: RvCx, _w: RvStr, _v: RvValue, _o: *mut RvValue) -> RvStatus {
    RV_ERR_UNSUPPORTED
}

fn fake_lua_table() -> RvLua {
    RvLua {
        size: u32::try_from(size_of::<RvLua>()).unwrap(),
        reserved: 0,
        raise: fake_raise,
        error_message: fake_error_message,
        clear_error: fake_clear_error,
        check_cancel: fake_check_cancel,
        mark: fake_mark,
        release_to: fake_release_to,
        new_string: fake_new_string,
        string_bytes: fake_string_bytes,
        new_table: fake_new_table,
        mark_list: fake_mark_list,
        is_list: fake_is_list,
        get: fake_get,
        get_field: fake_get_field,
        raw_get: fake_get,
        set: fake_set,
        set_field: fake_set_field,
        raw_len: fake_raw_len,
        set_metatable: stub_set_metatable,
        raw_equal: stub_raw_equal,
        iter_begin: fake_iter_begin,
        iter_next: fake_iter_next,
        new_function: fake_new_function,
        call: stub_call,
        return_values: fake_return_values,
        new_userdata: stub_new_ud,
        userdata_data: stub_ud_data,
        get_user_value: stub_get_uv,
        set_user_value: stub_set_uv,
        from_json: stub_from_json,
        to_json: stub_to_json,
    }
}

struct Harness {
    lua: RvLua,
    urls: RvValue,
}

impl Harness {
    fn open() -> Self {
        with_vm(|vm| *vm = FakeVm::default());
        let lua = fake_lua_table();
        let cx = RvCx { bits: 1 };
        // SAFETY: `lua` lives for the duration of `open`.
        let prelude = unsafe { LuaPrelude::from_raw(cx, &raw const lua) };
        let env = prelude.new_table(0, 1, false).unwrap();
        UrlsPack.open(&prelude, env, "urls").unwrap();
        let urls = prelude.get_field(env, "urls").unwrap().raw();
        assert_eq!(urls.kind, RV_TABLE);
        Self { lua, urls }
    }

    fn str_val(text: &str) -> RvValue {
        with_vm(|vm| {
            let id = vm.strings.len() as u64;
            vm.strings.push(text.as_bytes().to_vec());
            val(RV_STRING, id)
        })
    }

    fn read_str_val(v: RvValue) -> String {
        assert_eq!(v.kind, RV_STRING);
        with_vm(|vm| {
            String::from_utf8(vm.strings[usize::try_from(v.payload).unwrap()].clone()).unwrap()
        })
    }

    fn str_list(items: &[&str]) -> RvValue {
        with_vm(|vm| {
            let mut entries = BTreeMap::new();
            for (idx, text) in items.iter().enumerate() {
                let sid = vm.strings.len() as u64;
                vm.strings.push(text.as_bytes().to_vec());
                let lua_idx = i64::try_from(idx + 1).unwrap();
                entries.insert(Key::Int(lua_idx), val(RV_STRING, sid));
            }
            let id = vm.tables.len() as u64;
            vm.tables.push(Table {
                is_list: true,
                entries,
            });
            val(RV_TABLE, id)
        })
    }

    fn read_str_list(v: RvValue) -> Vec<String> {
        assert_eq!(v.kind, RV_TABLE);
        with_vm(|vm| {
            let tbl = &vm.tables[usize::try_from(v.payload).unwrap()];
            assert!(tbl.is_list, "expected marked Lua array");
            let mut out = Vec::with_capacity(tbl.entries.len());
            for idx in 1..=i64::try_from(tbl.entries.len()).unwrap() {
                let item = tbl.entries[&Key::Int(idx)];
                assert_eq!(item.kind, RV_STRING);
                let bytes = &vm.strings[usize::try_from(item.payload).unwrap()];
                out.push(String::from_utf8(bytes.clone()).unwrap());
            }
            out
        })
    }

    fn opts_table(fields: &[(&str, RvValue)]) -> RvValue {
        with_vm(|vm| {
            let mut entries = BTreeMap::new();
            for &(k, v) in fields {
                entries.insert(Key::Str(k.to_owned()), v);
            }
            let id = vm.tables.len() as u64;
            vm.tables.push(Table {
                is_list: false,
                entries,
            });
            val(RV_TABLE, id)
        })
    }

    fn call(&self, name: &str, args: &[RvValue]) -> Result<Vec<RvValue>, (RvStatus, String)> {
        let (call_fn, data) = with_vm(|vm| {
            vm.returns.clear();
            vm.error = None;
            let tbl = &vm.tables[usize::try_from(self.urls.payload).unwrap()];
            let fval = tbl.entries[&Key::Str(name.to_owned())];
            assert_eq!(fval.kind, RV_FUNCTION);
            let f = &vm.funcs[usize::try_from(fval.payload).unwrap()];
            (f.call, f.data)
        });
        let args_ptr = if args.is_empty() {
            ptr::null()
        } else {
            args.as_ptr()
        };
        // SAFETY: `self.lua` and `args` are valid for the call.
        let status = unsafe {
            call_fn(
                RvCx { bits: 1 },
                &raw const self.lua,
                data,
                args_ptr,
                args.len(),
            )
        };
        if status == RV_OK {
            Ok(with_vm(|vm| vm.returns.clone()))
        } else {
            let msg = with_vm(|vm| vm.error.clone().unwrap_or_default());
            Err((status, msg))
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        with_vm(|vm| *vm = FakeVm::default());
    }
}

#[test]
fn escaped_brackets_in_registered_names_stay_escaped_through_lua() {
    let h = Harness::open();
    for input in [
        "https://%5Btest.example/",
        "https://%5B%3A%3A1%5D:8443/",
        "//%5Bv1.example%5D/",
        "https://[::1]:8443/",
        "//[v1.example]/",
    ] {
        let res = h.call("parse", &[Harness::str_val(input)]).unwrap();
        assert_eq!(res.len(), 1, "{input}");
        let serialized = h.call("serialize", &res).unwrap();
        assert_eq!(Harness::read_str_val(serialized[0]), input);
    }
}

#[test]
fn parse_and_serialize_round_trip_through_lua_tables() {
    let h = Harness::open();
    let input = "https://alice%3A1:p:ss@example.com:8443/a/b%2Fc?k+1=v%2B1&flag#sec%201";
    let res = h.call("parse", &[Harness::str_val(input)]).unwrap();
    assert_eq!(res.len(), 1);
    let parsed = res[0];
    assert_eq!(parsed.kind, RV_TABLE);

    let serialized = h.call("serialize", &[parsed]).unwrap();
    assert_eq!(serialized.len(), 1);
    assert_eq!(Harness::read_str_val(serialized[0]), input);
}

#[test]
fn parse_validate_normalize_and_resolve_return_lua_errors_on_bad_urls() {
    let h = Harness::open();

    let bad_parse = h.call("parse", &[Harness::str_val("http://[::1")]).unwrap();
    assert_eq!(bad_parse.len(), 2);
    assert_eq!(bad_parse[0].kind, RV_NIL);
    assert!(Harness::read_str_val(bad_parse[1]).contains("invalid URL"));

    let ok_val = h.call("validate", &[Harness::str_val("/a/b?c=1")]).unwrap();
    assert_eq!(ok_val, vec![val(RV_BOOLEAN, 1)]);

    let bad_val = h
        .call("validate", &[Harness::str_val("http://[::1")])
        .unwrap();
    assert_eq!(bad_val.len(), 2);
    assert_eq!(bad_val[0], val(RV_BOOLEAN, 0));
    assert!(Harness::read_str_val(bad_val[1]).contains("invalid URL"));

    let norm = h
        .call(
            "normalize",
            &[Harness::str_val("HTTP://ExAmPlE.com:80/a/../b")],
        )
        .unwrap();
    assert_eq!(Harness::read_str_val(norm[0]), "http://example.com:80/b");

    let bad_norm = h
        .call("normalize", &[Harness::str_val("http://[::1")])
        .unwrap();
    assert_eq!(bad_norm[0].kind, RV_NIL);

    let resolved = h
        .call(
            "resolve",
            &[
                Harness::str_val("http://a/b/c/d?q#f"),
                Harness::str_val("../g"),
            ],
        )
        .unwrap();
    assert_eq!(Harness::read_str_val(resolved[0]), "http://a/b/g");

    let bad_res = h
        .call(
            "resolve",
            &[Harness::str_val("/relative"), Harness::str_val("g")],
        )
        .unwrap();
    assert_eq!(bad_res[0].kind, RV_NIL);
}

#[test]
fn wrong_argument_types_and_unknown_table_fields_raise_lua_errors() {
    let h = Harness::open();

    let (st, msg) = h.call("parse", &[val(RV_INTEGER, 42)]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.contains("expected string"));

    let (st, msg) = h.call("serialize", &[val(RV_INTEGER, 42)]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.contains("expected table"));

    // Table with an unknown field `hosts` fails fast.
    let bad_tbl = with_vm(|vm| {
        let sid = vm.strings.len() as u64;
        vm.strings.push(b"example.com".to_vec());
        let id = vm.tables.len() as u64;
        let mut entries = BTreeMap::new();
        entries.insert(Key::Str("hosts".to_owned()), val(RV_STRING, sid));
        vm.tables.push(Table {
            is_list: false,
            entries,
        });
        val(RV_TABLE, id)
    });
    let (st, msg) = h.call("serialize", &[bad_tbl]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.contains("unknown field"));
}

#[test]
fn canonical_normalizes_strips_ports_fragments_and_trackers() {
    let h = Harness::open();

    let cases = [
        ("https://example.com", "https://example.com/"),
        (
            "HTTP://ExAmPlE.com:80/a/b/../c/%7euser/%2f#top",
            "http://example.com/a/c/~user/%2F",
        ),
        ("https://example.com:443/#section", "https://example.com/"),
        ("http://example.com:8080#frag", "http://example.com:8080/"),
        (
            "https://example.com?utm_source=x&id=D000031992&fbclid=1&gclid=2&page=2&srsltid=3&msclkid=4&igshid=5#s",
            "https://example.com/?id=D000031992&page=2",
        ),
        (
            "https://example.com/path?utm_medium=email&fbclid=abc",
            "https://example.com/path",
        ),
        ("https://example.com/path?", "https://example.com/path"),
        (
            "../rel/%7epage?utm_term=z&keep=1#frag",
            "../rel/~page?keep=1",
        ),
    ];
    for (input, expected) in cases {
        let res = h.call("canonical", &[Harness::str_val(input)]).unwrap();
        assert_eq!(res.len(), 1, "expected 1 return for {input:?}");
        assert_eq!(Harness::read_str_val(res[0]), expected, "for {input:?}");
    }

    let bad = h
        .call("canonical", &[Harness::str_val("http://[::1")])
        .unwrap();
    assert_eq!(bad.len(), 2);
    assert_eq!(bad[0].kind, RV_NIL);
    assert!(Harness::read_str_val(bad[1]).contains("invalid URL"));

    let (st, msg) = h.call("canonical", &[val(RV_INTEGER, 7)]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.canonical: expected string for input, got integer"
    );
}

#[test]
fn dedup_collapses_canonical_duplicates_and_respects_canonicalize_false() {
    let h = Harness::open();

    let empty = h.call("dedup", &[Harness::str_list(&[])]).unwrap();
    assert_eq!(Harness::read_str_list(empty[0]), Vec::<String>::new());

    let list = Harness::str_list(&[
        "https://Example.com",
        "https://example.com:443/#top",
        "https://example.com/p?id=D000031992&utm_source=x&page=2",
        "https://example.com/?utm_source=x&srsltid=y",
        "http://example.com:8080/",
    ]);
    let res = h.call("dedup", &[list]).unwrap();
    assert_eq!(
        Harness::read_str_list(res[0]),
        vec![
            "https://example.com/",
            "https://example.com/p?id=D000031992&page=2",
            "http://example.com:8080/",
        ]
    );

    // Explicit `nil` opts matches omitted opts.
    let res_nil = h.call("dedup", &[list, val(RV_NIL, 0)]).unwrap();
    assert_eq!(
        Harness::read_str_list(res_nil[0]),
        Harness::read_str_list(res[0])
    );

    // Boolean `false` and `{ canonicalize = false }` preserve `#fragment` and explicit ports.
    let frags = Harness::str_list(&[
        "https://Example.com/#top",
        "https://example.com/#top",
        "https://example.com/#bottom",
        "https://example.com:443/#top",
    ]);
    let expected_lossless = vec![
        "https://example.com/#top",
        "https://example.com/#bottom",
        "https://example.com:443/#top",
    ];
    let by_bool = h.call("dedup", &[frags, val(RV_BOOLEAN, 0)]).unwrap();
    assert_eq!(Harness::read_str_list(by_bool[0]), expected_lossless);

    let opts_tbl = Harness::opts_table(&[("canonicalize", val(RV_BOOLEAN, 0))]);
    let by_tbl = h.call("dedup", &[frags, opts_tbl]).unwrap();
    assert_eq!(Harness::read_str_list(by_tbl[0]), expected_lossless);

    let by_bool_true = h.call("dedup", &[list, val(RV_BOOLEAN, 1)]).unwrap();
    assert_eq!(
        Harness::read_str_list(by_bool_true[0]),
        Harness::read_str_list(res[0])
    );
}

#[test]
fn dedup_handles_invalid_urls_and_rejects_bad_arguments() {
    let h = Harness::open();

    let with_bad = Harness::str_list(&[
        "https://example.com",
        "http://[::1",
        "https://EXAMPLE.com/#frag",
    ]);
    let default_err = h.call("dedup", &[with_bad]).unwrap();
    assert_eq!(default_err.len(), 2);
    assert_eq!(default_err[0].kind, RV_NIL);
    assert!(
        Harness::read_str_val(default_err[1]).starts_with("invalid URL at index 2: "),
        "got {:?}",
        Harness::read_str_val(default_err[1])
    );

    let drop_opts = Harness::opts_table(&[("drop_invalid", val(RV_BOOLEAN, 1))]);
    let dropped = h.call("dedup", &[with_bad, drop_opts]).unwrap();
    assert_eq!(
        Harness::read_str_list(dropped[0]),
        vec!["https://example.com/"]
    );

    let lossless_drop = Harness::opts_table(&[
        ("canonicalize", val(RV_BOOLEAN, 0)),
        ("drop_invalid", val(RV_BOOLEAN, 1)),
    ]);
    let dropped_lossless = h.call("dedup", &[with_bad, lossless_drop]).unwrap();
    assert_eq!(
        Harness::read_str_list(dropped_lossless[0]),
        vec!["https://example.com", "https://example.com/#frag"]
    );

    // Non-table list.
    let (st, msg) = h.call("dedup", &[Harness::str_val("nope")]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(msg, "urls.dedup: expected table for list, got string");

    // Sparse table with a hole at index 2.
    let holey = with_vm(|vm| {
        let s1 = vm.strings.len() as u64;
        vm.strings.push(b"https://a.example/".to_vec());
        let s3 = vm.strings.len() as u64;
        vm.strings.push(b"https://b.example/".to_vec());
        let mut entries = BTreeMap::new();
        entries.insert(Key::Int(1), val(RV_STRING, s1));
        entries.insert(Key::Int(3), val(RV_STRING, s3));
        let id = vm.tables.len() as u64;
        vm.tables.push(Table {
            is_list: true,
            entries,
        });
        val(RV_TABLE, id)
    });
    let (st, msg) = h.call("dedup", &[holey]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.starts_with("urls.dedup: list "));

    // Non-string element in list.
    let bad_elem = with_vm(|vm| {
        let mut entries = BTreeMap::new();
        entries.insert(Key::Int(1), val(RV_INTEGER, 99));
        let id = vm.tables.len() as u64;
        vm.tables.push(Table {
            is_list: true,
            entries,
        });
        val(RV_TABLE, id)
    });
    let (st, msg) = h.call("dedup", &[bad_elem]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.dedup: expected string for list element, got integer"
    );

    // Bad opts type, unknown opts key, non-string opts key, and non-boolean opts value.
    let empty = Harness::str_list(&[]);
    let (st, msg) = h.call("dedup", &[empty, val(RV_INTEGER, 1)]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.dedup: expected boolean or table for opts, got integer"
    );

    let unknown_opt = Harness::opts_table(&[("keep_frag", val(RV_BOOLEAN, 1))]);
    let (st, msg) = h.call("dedup", &[empty, unknown_opt]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.contains("unknown option"));

    let bad_opt_val = Harness::opts_table(&[("canonicalize", val(RV_INTEGER, 1))]);
    let (st, msg) = h.call("dedup", &[empty, bad_opt_val]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.dedup: expected boolean for opts.canonicalize, got integer"
    );

    let int_key_opts = Harness::str_list(&["https://example.com"]);
    let (st, msg) = h.call("dedup", &[empty, int_key_opts]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(msg, "urls.dedup: opts keys must be strings, got integer");
}

#[test]
fn is_public_web_admits_public_urls_and_rejects_ssrf_or_internal_targets() {
    let h = Harness::open();

    for good in [
        "https://www.sec.gov/Archives/edgar/data/320193/000032019323000106/aapl-20230930.htm",
        "https://en.wikipedia.org/wiki/Bloomberg_L.P.",
        "http://example-site.co.uk:80/path",
        "https://sub.domain.org:443/a?b=1#c",
    ] {
        let res = h.call("is_public_web", &[Harness::str_val(good)]).unwrap();
        assert_eq!(res, vec![val(RV_BOOLEAN, 1)], "for {good:?}");
    }

    let rejected: &[(&str, &str)] = &[
        (
            "https://%6c%6f%63%61%6c%68%6f%73%74/",
            "host must be a multi-label public domain",
        ),
        (
            "https://foo.%6c%6f%63%61%6c/",
            "reserved or internal domain is not allowed",
        ),
        ("https://[::1]/", "IP-literal hosts are not allowed"),
        (
            "https://[::ffff:127.0.0.1]/",
            "IP-literal hosts are not allowed",
        ),
        ("https://0177.0.0.1/", "IP-literal hosts are not allowed"),
        ("https://0x7f000001/", "IP-literal hosts are not allowed"),
        ("https://127.0.0.0x1/", "IP-literal hosts are not allowed"),
        ("https://2130706433/", "IP-literal hosts are not allowed"),
        ("https://127.1/", "IP-literal hosts are not allowed"),
        (
            "http://169.254.169.254/latest/meta-data/",
            "IP-literal hosts are not allowed",
        ),
        (
            "https://metadata.internal/",
            "reserved or internal domain is not allowed",
        ),
        (
            "https://printer.local/",
            "reserved or internal domain is not allowed",
        ),
        (
            "https://router.home.arpa/",
            "reserved or internal domain is not allowed",
        ),
        (
            "https://10.0.0.1.in-addr.arpa/",
            "reserved or internal domain is not allowed",
        ),
        (
            "https://hidden.onion/",
            "reserved or internal domain is not allowed",
        ),
        (
            "https://localhost/",
            "host must be a multi-label public domain",
        ),
        (
            "https://app.localhost/",
            "reserved or internal domain is not allowed",
        ),
        (
            "https://admin:secret@bloomberg.com/",
            "URL must not contain userinfo credentials",
        ),
        ("ftp://bloomberg.com/file", "scheme must be http or https"),
        ("javascript:alert(1)", "scheme must be http or https"),
        ("file:///etc/passwd", "scheme must be http or https"),
        ("https://bloomberg.com:8080/", "port must be 80 or 443"),
    ];
    for &(input, expected_reason) in rejected {
        let res = h.call("is_public_web", &[Harness::str_val(input)]).unwrap();
        assert_eq!(res.len(), 2, "expected (false, err) for {input:?}");
        assert_eq!(res[0], val(RV_BOOLEAN, 0), "for {input:?}");
        assert_eq!(
            Harness::read_str_val(res[1]),
            expected_reason,
            "for {input:?}"
        );
    }

    let (st, msg) = h.call("is_public_web", &[val(RV_INTEGER, 9)]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.is_public_web: expected string for input, got integer"
    );
    let (st_nil, msg_nil) = h.call("is_public_web", &[]).unwrap_err();
    assert_eq!(st_nil, RV_ERR_LUA);
    assert_eq!(
        msg_nil,
        "urls.is_public_web: expected string for input, got nil"
    );
}

#[test]
fn dedup_public_only_option_filters_mixed_list_and_validates_option_type() {
    let h = Harness::open();

    let mixed = Harness::str_list(&[
        "https://www.sec.gov/Archives/edgar?utm_source=feed#sec",
        "https://WWW.SEC.GOV:443/Archives/edgar",
        "https://%6c%6f%63%61%6c%68%6f%73%74/secret",
        "http://169.254.169.254/latest/meta-data/",
        "https://0177.0.0.1/",
        "https://0x7f000001/",
        "https://router.home.arpa/",
        "https://hidden.onion/",
        "https://admin:secret@bloomberg.com/",
        "https://bloomberg.com:8080/",
        "file:///etc/passwd",
        "http://[::1",
        "https://en.wikipedia.org/wiki/Bloomberg_L.P.?fbclid=123#top",
        "http://example-site.co.uk:80/path",
    ]);

    let filter_opts = Harness::opts_table(&[
        ("canonicalize", val(RV_BOOLEAN, 1)),
        ("public_only", val(RV_BOOLEAN, 1)),
        ("drop_invalid", val(RV_BOOLEAN, 1)),
    ]);
    let filtered = h.call("dedup", &[mixed, filter_opts]).unwrap();
    assert_eq!(
        Harness::read_str_list(filtered[0]),
        vec![
            "https://www.sec.gov/Archives/edgar",
            "https://en.wikipedia.org/wiki/Bloomberg_L.P.",
            "http://example-site.co.uk/path",
        ]
    );

    let strict_opts = Harness::opts_table(&[
        ("public_only", val(RV_BOOLEAN, 1)),
        ("drop_invalid", val(RV_BOOLEAN, 0)),
    ]);
    let strict_non_public = h.call("dedup", &[mixed, strict_opts]).unwrap();
    assert_eq!(strict_non_public.len(), 2);
    assert_eq!(strict_non_public[0].kind, RV_NIL);
    assert_eq!(
        Harness::read_str_val(strict_non_public[1]),
        "non-public URL at index 3: host must be a multi-label public domain"
    );

    let with_syntax_err = Harness::str_list(&["https://www.sec.gov/", "http://[::1"]);
    let strict_syntax = h.call("dedup", &[with_syntax_err, strict_opts]).unwrap();
    assert_eq!(strict_syntax.len(), 2);
    assert_eq!(strict_syntax[0].kind, RV_NIL);
    assert!(
        Harness::read_str_val(strict_syntax[1])
            .starts_with("invalid URL at index 2: invalid URL at byte ")
    );

    let bad_pub_opt = Harness::opts_table(&[("public_only", Harness::str_val("true"))]);
    let (st, msg) = h
        .call("dedup", &[Harness::str_list(&[]), bad_pub_opt])
        .unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.dedup: expected boolean for opts.public_only, got string"
    );
}

#[test]
fn extract_basic_mixed_schemes_returns_marked_sequence_and_removes_urls() {
    let h = Harness::open();
    let text = "See http://example.com/a and https://example.org/b for details.";
    let res = h.call("extract", &[Harness::str_val(text)]).unwrap();
    assert_eq!(res.len(), 2);
    assert_eq!(
        Harness::read_str_list(res[0]),
        vec!["http://example.com/a", "https://example.org/b"]
    );
    assert_eq!(Harness::read_str_val(res[1]), "See  and  for details.");

    // Explicit `nil` opts matches omitted opts.
    let res_nil = h
        .call("extract", &[Harness::str_val(text), val(RV_NIL, 0)])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(res_nil[0]),
        Harness::read_str_list(res[0])
    );
    assert_eq!(
        Harness::read_str_val(res_nil[1]),
        Harness::read_str_val(res[1])
    );
}

#[test]
fn extract_balanced_parens_wikipedia_and_trailing_punctuation() {
    let h = Harness::open();
    let wiki = "[Mercury](https://en.wikipedia.org/wiki/Mercury_(company)), \
                [Bloomberg](https://en.wikipedia.org/wiki/Bloomberg_L.P.), \
                and <https://en.wikipedia.org/wiki/Bloomberg_(disambiguation)> \"Title\"";
    let res = h.call("extract", &[Harness::str_val(wiki)]).unwrap();
    assert_eq!(
        Harness::read_str_list(res[0]),
        vec![
            "https://en.wikipedia.org/wiki/Mercury_(company)",
            "https://en.wikipedia.org/wiki/Bloomberg_L.P.",
            "https://en.wikipedia.org/wiki/Bloomberg_(disambiguation)",
        ]
    );
    assert_eq!(
        Harness::read_str_val(res[1]),
        "[Mercury](), [Bloomberg](), and <> \"Title\""
    );

    let prose = "See https://example.com/a, https://example.com/b., and (https://example.com/c)!";
    let res_prose = h.call("extract", &[Harness::str_val(prose)]).unwrap();
    assert_eq!(
        Harness::read_str_list(res_prose[0]),
        vec![
            "https://example.com/a",
            "https://example.com/b",
            "https://example.com/c",
        ]
    );
    assert_eq!(Harness::read_str_val(res_prose[1]), "See , ., and ()!");
}

#[test]
fn extract_canonicalization_dedup_and_placeholders() {
    let h = Harness::open();
    let text = "First https://Example.COM:443/a?utm_source=x#top then https://example.com/a";

    let dedup_opts = Harness::opts_table(&[("placeholder", Harness::str_val("{n}:{host}"))]);
    let deduped = h
        .call("extract", &[Harness::str_val(text), dedup_opts])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(deduped[0]),
        vec!["https://example.com/a"]
    );
    assert_eq!(
        Harness::read_str_val(deduped[1]),
        "First 1:example.com then 1:example.com"
    );

    let no_dedup_opts = Harness::opts_table(&[
        ("dedup", val(RV_BOOLEAN, 0)),
        ("placeholder", Harness::str_val("{n}:{host}")),
    ]);
    let repeated = h
        .call("extract", &[Harness::str_val(text), no_dedup_opts])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(repeated[0]),
        vec!["https://example.com/a", "https://example.com/a"]
    );
    assert_eq!(
        Harness::read_str_val(repeated[1]),
        "First 1:example.com then 2:example.com"
    );

    let lossless_opts = Harness::opts_table(&[("canonicalize", val(RV_BOOLEAN, 0))]);
    let lossless = h
        .call("extract", &[Harness::str_val(text), lossless_opts])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(lossless[0]),
        vec![
            "https://example.com:443/a?utm_source=x#top",
            "https://example.com/a",
        ]
    );

    let md = "[SEC](https://www.sec.gov/x)";
    let md_opts = Harness::opts_table(&[("placeholder", Harness::str_val("url:{n}:{host}"))]);
    let md_res = h.call("extract", &[Harness::str_val(md), md_opts]).unwrap();
    assert_eq!(
        Harness::read_str_list(md_res[0]),
        vec!["https://www.sec.gov/x"]
    );
    assert_eq!(Harness::read_str_val(md_res[1]), "[SEC](url:1:www.sec.gov)");

    let literal_braces =
        Harness::opts_table(&[("placeholder", Harness::str_val("{x}{n}{{host}}"))]);
    let brace_res = h
        .call("extract", &[Harness::str_val(md), literal_braces])
        .unwrap();
    assert_eq!(
        Harness::read_str_val(brace_res[1]),
        "[SEC]({x}1{www.sec.gov})"
    );
}

#[test]
fn extract_strip_markdown_links_and_public_only_scrubbing() {
    let h = Harness::open();
    let strip_opts = Harness::opts_table(&[("strip_markdown_links", val(RV_BOOLEAN, 1))]);
    let md = "Read [Bloomberg](https://bloomberg.com), [](https://puck.news/), \
              [[1]](https://example.com), [Wiki](<https://en.wikipedia.org/wiki/Bloomberg_L.P.> \"Title\"), \
              and https://bare.example/path.";
    let res = h
        .call("extract", &[Harness::str_val(md), strip_opts])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(res[0]),
        vec![
            "https://bloomberg.com/",
            "https://puck.news/",
            "https://example.com/",
            "https://en.wikipedia.org/wiki/Bloomberg_L.P.",
            "https://bare.example/path",
        ]
    );
    assert_eq!(
        Harness::read_str_val(res[1]),
        "Read Bloomberg, , [1], Wiki, and ."
    );

    // Conflicting strip_markdown_links + non-empty placeholder raises lua_runtime.
    let conflict = Harness::opts_table(&[
        ("strip_markdown_links", val(RV_BOOLEAN, 1)),
        ("placeholder", Harness::str_val("url:{n}")),
    ]);
    let (st, msg) = h
        .call("extract", &[Harness::str_val("x"), conflict])
        .unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(
        msg,
        "urls.extract: strip_markdown_links cannot be combined with a non-empty placeholder"
    );

    // public_only SSRF scrubbing strips non-public URLs from both found and rewritten.
    let mixed = "ok https://www.sec.gov/a meta http://169.254.169.254/latest/meta-data/ local https://intranet.local/x";
    let pub_opts = Harness::opts_table(&[("public_only", val(RV_BOOLEAN, 1))]);
    let scrubbed = h
        .call("extract", &[Harness::str_val(mixed), pub_opts])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(scrubbed[0]),
        vec!["https://www.sec.gov/a"]
    );
    assert_eq!(Harness::read_str_val(scrubbed[1]), "ok  meta  local ");

    // With strip_markdown_links + public_only, blocked link collapses to anchor.
    let mixed_md = "[SEC](https://www.sec.gov/a) [Meta](http://169.254.169.254/latest/meta-data/)";
    let pub_strip_opts = Harness::opts_table(&[
        ("public_only", val(RV_BOOLEAN, 1)),
        ("strip_markdown_links", val(RV_BOOLEAN, 1)),
    ]);
    let scrubbed_md = h
        .call("extract", &[Harness::str_val(mixed_md), pub_strip_opts])
        .unwrap();
    assert_eq!(
        Harness::read_str_list(scrubbed_md[0]),
        vec!["https://www.sec.gov/a"]
    );
    assert_eq!(Harness::read_str_val(scrubbed_md[1]), "SEC Meta");
}

#[test]
fn extract_ignores_false_positives_and_rejects_bad_lua_arguments() {
    let h = Harness::open();
    let text = "std::vector 12:30 mailto:a@b.com ftp://files.example.com/x foohttps://example.com http://[::1";
    let res = h.call("extract", &[Harness::str_val(text)]).unwrap();
    assert_eq!(Harness::read_str_list(res[0]), Vec::<String>::new());
    assert_eq!(Harness::read_str_val(res[1]), text);

    // Non-string text.
    let (st, msg) = h.call("extract", &[val(RV_INTEGER, 1)]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(msg, "urls.extract: expected string for text, got integer");

    // Non-table opts (including boolean).
    for bad_opts in [val(RV_INTEGER, 1), val(RV_BOOLEAN, 0)] {
        let (st, msg) = h
            .call("extract", &[Harness::str_val("x"), bad_opts])
            .unwrap_err();
        assert_eq!(st, RV_ERR_LUA);
        assert!(msg.starts_with("urls.extract: expected table for opts, got "));
    }

    // Non-string opts key.
    let int_key = Harness::str_list(&["x"]);
    let (st, msg) = h
        .call("extract", &[Harness::str_val("x"), int_key])
        .unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert_eq!(msg, "urls.extract: opts keys must be strings, got integer");

    // Unknown opts key.
    let unknown = Harness::opts_table(&[("bogus", val(RV_BOOLEAN, 1))]);
    let (st, msg) = h
        .call("extract", &[Harness::str_val("x"), unknown])
        .unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.starts_with("urls.extract: unknown option "));

    // Wrong option value types.
    let bad_bools: &[(&str, RvValue)] = &[
        ("canonicalize", val(RV_INTEGER, 1)),
        ("dedup", Harness::str_val("yes")),
        ("public_only", val(RV_INTEGER, 0)),
        ("strip_markdown_links", val(RV_INTEGER, 1)),
        ("placeholder", val(RV_BOOLEAN, 1)),
    ];
    for &(key, value) in bad_bools {
        let tbl = Harness::opts_table(&[(key, value)]);
        let (st, msg) = h
            .call("extract", &[Harness::str_val("x"), tbl])
            .unwrap_err();
        assert_eq!(st, RV_ERR_LUA, "for {key}");
        assert!(
            msg.starts_with("urls.extract: expected "),
            "unexpected message for {key}: {msg:?}"
        );
    }

    // Non-UTF-8 text, placeholder, and opts key.
    let bad_utf8 = with_vm(|vm| {
        let id = vm.strings.len() as u64;
        vm.strings.push(vec![0xFF, 0xFE]);
        val(RV_STRING, id)
    });
    let (st, msg) = h.call("extract", &[bad_utf8]).unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.starts_with("urls.extract: "), "got {msg:?}");

    let bad_ph = Harness::opts_table(&[("placeholder", bad_utf8)]);
    let (st, msg) = h
        .call("extract", &[Harness::str_val("x"), bad_ph])
        .unwrap_err();
    assert_eq!(st, RV_ERR_LUA);
    assert!(msg.starts_with("urls.extract: "), "got {msg:?}");
}
