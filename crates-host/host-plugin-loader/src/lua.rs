//! The `RvLua` C vtable and `RV_PACK_OPEN` bridge for native preludes.
//!
//! Each active [`PreludeFrame`] call frame is pushed onto a thread-local stack
//! with its `cx_bits` token and `Arc<Plugin>`. Every `RvLua` function
//! validates that `cx.bits` matches the innermost frame on the calling
//! thread before touching the frame, returning `RV_ERR_MISUSE` for stale,
//! foreign, or cross-thread tokens. Every native function and userdata
//! instance created through `RvLua` stores a [`DropGuard`] whose `_plugin`
//! field drops *after* `drop_fn(data)` runs, keeping the Plugin's library
//! mapped until every section VM finishes `lua_close`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::{ptr, slice};

use runvil_plugin_sys::{
    RV_ERR_MISUSE, RV_ERR_UNSUPPORTED, RV_OK, RV_PACK_OPEN, RvBytes, RvCx, RvDrop, RvFunction,
    RvFunctionInfo, RvIter, RvLua, RvMark, RvMethod, RvPackOpenArgs, RvStatus, RvStr,
    RvUserdataType, RvValue,
};
use runvil_prelude::{
    LuaIter, LuaMark, LuaStatus, LuaValue, MAX_LINE_BYTES, MAX_NAME_BYTES, MAX_USER_VALUES,
    MAX_VALUES, NativeCallback, PreludeFrame, UserdataSpec,
};
use runvil_types::PackId;

use crate::plugin::Plugin;
use crate::session::{self, RESERVED, Shape, rv_str, shape, size_field};

#[cfg(test)]
#[path = "lua-tests.rs"]
mod tests;

const FN_INFO: Shape = shape!("new_function", "info", "RvFunctionInfo");
const UD_TYPE: Shape = shape!("new_userdata", "ty", "RvUserdataType");

/// One active native Lua call on the current thread.
struct Frame {
    cx_bits: u64,
    /// Pointer to the live `PreludeFrame<'_>` on the stack of `with_frame`.
    host: *mut (),
    plugin: Arc<Plugin>,
}

thread_local! {
    /// Stack of active `PreludeFrame` calls on this thread, innermost last.
    static STACK: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// Runs `f` with `host` and `plugin` pushed as the innermost active `RvLua`
/// frame on the current thread, popping the frame unconditionally when `f`
/// returns or unwinds.
fn with_frame<R>(
    host: &mut PreludeFrame<'_>,
    plugin: &Arc<Plugin>,
    f: impl FnOnce(RvCx) -> R,
) -> R {
    struct PopGuard;
    impl Drop for PopGuard {
        fn drop(&mut self) {
            STACK.with(|stack| {
                stack.borrow_mut().pop();
            });
        }
    }

    let cx_bits = host.cx_bits();
    let host_ptr = std::ptr::from_mut(host).cast::<()>();
    STACK.with(|stack| {
        stack.borrow_mut().push(Frame {
            cx_bits,
            host: host_ptr,
            plugin: Arc::clone(plugin),
        });
    });
    let _guard = PopGuard;
    f(RvCx { bits: cx_bits })
}

/// Runs `f` on the innermost active `PreludeFrame` if and only if its `cx_bits`
/// matches `cx.bits`. While `f` runs, the frame is popped off `STACK` so
/// re-entrant misuse cannot alias `&mut PreludeFrame`; nested Lua calls push
/// their own frame with a distinct `cx_bits`.
fn with_active<R>(
    cx: RvCx,
    default: R,
    f: impl FnOnce(&mut PreludeFrame<'_>, &Arc<Plugin>) -> R,
) -> R {
    struct RestoreGuard(Option<Frame>);
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            if let Some(frame) = self.0.take() {
                STACK.with(|stack| stack.borrow_mut().push(frame));
            }
        }
    }

    let popped = STACK.with(|stack| {
        let mut stack = stack.borrow_mut();
        if stack.last().is_some_and(|top| top.cx_bits == cx.bits) {
            stack.pop()
        } else {
            None
        }
    });
    let Some(frame) = popped else {
        return default;
    };
    let host_ptr = frame.host;
    let plugin = Arc::clone(&frame.plugin);
    let _restore = RestoreGuard(Some(frame));
    // SAFETY: `frame.host` points to the live `PreludeFrame` on the stack of
    // `with_frame`, popped from `STACK` so this is its sole mutable borrow.
    let host = unsafe { &mut *host_ptr.cast::<PreludeFrame<'_>>() };
    f(host, &plugin)
}

/// Owns a Plugin's native `data` pointer and its `drop_fn`, dropping
/// `drop_fn(data)` *before* releasing `_plugin` so the Plugin's library
/// stays mapped until after cleanup returns.
struct DropGuard {
    data: usize,
    drop_fn: Option<RvDrop>,
    _plugin: Arc<Plugin>,
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        if let Some(drop_fn) = self.drop_fn {
            let ptr: *mut c_void = ptr::with_exposed_provenance_mut(self.data);
            // SAFETY: `drop_fn` and `ptr` were registered by the Plugin
            // whose `Arc<Plugin>` is still held in `self._plugin`.
            if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| unsafe { drop_fn(ptr) }))
            {
                std::mem::forget(payload);
            }
        }
    }
}

/// The static `RvLua` vtable passed to `RV_PACK_OPEN` and every
/// `RvFunction`.
static RV_LUA: RvLua = RvLua {
    size: size_field::<RvLua>(),
    reserved: 0,
    raise: c_raise,
    error_message: c_error_message,
    clear_error: c_clear_error,
    check_cancel: c_check_cancel,
    mark: c_mark,
    release_to: c_release_to,
    new_string: c_new_string,
    string_bytes: c_string_bytes,
    new_table: c_new_table,
    mark_list: c_mark_list,
    is_list: c_is_list,
    get: c_get,
    get_field: c_get_field,
    raw_get: c_raw_get,
    set: c_set,
    set_field: c_set_field,
    raw_len: c_raw_len,
    set_metatable: c_set_metatable,
    raw_equal: c_raw_equal,
    iter_begin: c_iter_begin,
    iter_next: c_iter_next,
    new_function: c_new_function,
    call: c_call,
    return_values: c_return_values,
    new_userdata: c_new_userdata,
    userdata_data: c_userdata_data,
    get_user_value: c_get_user_value,
    set_user_value: c_set_user_value,
    from_json: c_from_json,
    to_json: c_to_json,
};

/// Sends `RV_PACK_OPEN` to `handle` on the active `PreludeFrame` for one section
/// VM. A Pack that answers `RV_ERR_UNSUPPORTED` has no native prelude and
/// succeeds as a no-op.
pub(crate) fn open_prelude(
    handle: &crate::pack::PackHandle,
    host: &mut PreludeFrame<'_>,
    env: LuaValue,
    pack_id: &PackId,
) -> Result<(), String> {
    let resource_text = if handle.restored {
        "{}".to_owned()
    } else {
        match crate::plugin::read_resources(&handle.run.resources) {
            Ok(text) => text,
            // `native_prelude` defines a string-only error channel at the Lua boundary.
            Err(err) => return Err(err.to_string()),
        }
    };
    let id_text = pack_id.to_string();
    let mut call = runvil_plugin_sys::RvCall {
        resources: rv_str(&resource_text),
        ..handle.new_call(RV_PACK_OPEN)
    };
    let (status, mut session) = with_frame(host, handle.run.plugin(), |lua_cx| {
        session::open(RV_PACK_OPEN, |ctx| {
            let args = RvPackOpenArgs {
                size: size_field::<RvPackOpenArgs>(),
                reserved: 0,
                ctx,
                lua_cx,
                pack_id: rv_str(&id_text),
                env: to_rv(env),
                lua: &raw const RV_LUA,
                refuse: session::refuse::<RV_PACK_OPEN>,
            };
            call.args = (&raw const args).cast();
            // SAFETY: `call` carries this Pack instance's pointers and
            // live `RvPackOpenArgs` for the duration of the call.
            unsafe { handle.send(&mut call) }
        })
    });
    if let Some(reason) = session.refusal.take() {
        return Err(reason);
    }
    if let Some(misuse) = session.misuse.take() {
        return Err(format!("the Plugin misused RV_PACK_OPEN: {misuse}"));
    }
    match status {
        RV_OK | RV_ERR_UNSUPPORTED => Ok(()),
        _ => match host.error_message() {
            Ok(msg) if !msg.is_empty() => Err(msg.to_owned()),
            Ok(_) | Err(_) => Err(format!("RV_PACK_OPEN returned status {status}")),
        },
    }
}

fn to_rv(v: LuaValue) -> RvValue {
    RvValue {
        kind: v.kind,
        reserved: v.reserved,
        payload: v.payload,
    }
}

fn from_rv(v: RvValue) -> LuaValue {
    LuaValue {
        kind: v.kind,
        reserved: v.reserved,
        payload: v.payload,
    }
}

/// Reads a UTF-8 `RvStr` from a Plugin, returning `Err(msg)` on NULL with
/// nonzero length or invalid UTF-8.
///
/// # Safety
/// When `s.len > 0` and `!s.ptr.is_null()`, `s.ptr` must be valid for
/// `s.len` bytes for `'a`.
unsafe fn read_str<'a>(s: RvStr) -> Result<&'a str, &'static str> {
    if s.len == 0 {
        return Ok("");
    }
    if s.ptr.is_null() {
        return Err("string has a NULL pointer and a nonzero length");
    }
    // SAFETY: caller guarantees `s.ptr` is valid for `s.len` bytes.
    let bytes = unsafe { slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) };
    std::str::from_utf8(bytes).map_err(|_| "string is not valid UTF-8")
}

/// Writes `value` into `out` when `out` is non-NULL and aligned.
///
/// # Safety
/// `out` must be NULL or valid for writes of `T`.
unsafe fn write_out<T>(out: *mut T, value: T) -> bool {
    if out.is_null() || !out.is_aligned() {
        return false;
    }
    // SAFETY: `out` is non-NULL, aligned, and caller guarantees writable.
    unsafe { out.write(value) };
    true
}

fn wrap_callback(func: RvFunction, data: usize, plugin: Arc<Plugin>) -> NativeCallback {
    Arc::new(move |host, args| {
        let rv_args: Vec<RvValue> = args.iter().copied().map(to_rv).collect();
        let args_ptr = if rv_args.is_empty() {
            ptr::null()
        } else {
            rv_args.as_ptr()
        };
        let data_ptr: *mut c_void = ptr::with_exposed_provenance_mut(data);
        let status = with_frame(host, &plugin, |cx| {
            // SAFETY: `func` belongs to `plugin`, which is kept alive by
            // `plugin`, and `rv_args` and `RV_LUA` stay live for the call.
            unsafe { func(cx, &raw const RV_LUA, data_ptr, args_ptr, rv_args.len()) }
        });
        LuaStatus::from_raw(status)
    })
}

/// Wraps a userdata method or metamethod callback, reading `data` from
/// `args[0]` (the receiver userdata).
fn wrap_ud_callback(func: RvFunction, type_id: usize, plugin: Arc<Plugin>) -> NativeCallback {
    Arc::new(move |host, args| {
        let data_ptr = match args.first() {
            Some(&first) => match host.userdata_data(first, type_id) {
                Ok(ptr) => ptr,
                Err(s) => return s,
            },
            None => return host.misuse("userdata callback missing receiver"),
        };
        let rv_args: Vec<RvValue> = args.iter().copied().map(to_rv).collect();
        let args_ptr = if rv_args.is_empty() {
            ptr::null()
        } else {
            rv_args.as_ptr()
        };
        let status = with_frame(host, &plugin, |cx| {
            // SAFETY: `func` belongs to `plugin`, `data_ptr` belongs to
            // `type_id`, and `rv_args` stays live for the call.
            unsafe { func(cx, &raw const RV_LUA, data_ptr, args_ptr, rv_args.len()) }
        });
        LuaStatus::from_raw(status)
    })
}

unsafe extern "C" fn c_raise(cx: RvCx, message: RvStr) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        // SAFETY: contract guarantees `message` is valid for the call.
        match unsafe { read_str(message) } {
            Ok(msg) => host.raise(msg).raw(),
            Err(why) => host.misuse(why).raw(),
        }
    })
}

unsafe extern "C" fn c_error_message(cx: RvCx, out: *mut RvStr) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("error_message out pointer is NULL").raw();
        }
        match host.error_message() {
            Ok(msg) => {
                // SAFETY: `out` was checked non-NULL and aligned.
                unsafe { out.write(rv_str(msg)) };
                RV_OK
            }
            Err(s) => s.raw(),
        }
    })
}

unsafe extern "C" fn c_clear_error(cx: RvCx) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| host.clear_error().raw())
}

unsafe extern "C" fn c_check_cancel(cx: RvCx) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| host.check_cancel().raw())
}

unsafe extern "C" fn c_mark(cx: RvCx, out: *mut RvMark) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("mark out pointer is NULL").raw();
        }
        match host.mark() {
            Ok(LuaMark(bits)) => {
                // SAFETY: `out` was checked non-NULL and aligned.
                unsafe { out.write(RvMark { bits }) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` was checked non-NULL and aligned.
                unsafe { out.write(RvMark { bits: 0 }) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_release_to(cx: RvCx, mark: RvMark) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        host.release_to(LuaMark(mark.bits)).raw()
    })
}

unsafe extern "C" fn c_new_string(cx: RvCx, bytes: RvBytes, out: *mut RvValue) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("new_string out pointer is NULL").raw();
        }
        let slice = if bytes.len == 0 {
            &[]
        } else if bytes.ptr.is_null() {
            // SAFETY: `out` is writable.
            unsafe { out.write(to_rv(LuaValue::nil())) };
            return host
                .misuse("new_string has a NULL pointer and a nonzero length")
                .raw();
        } else {
            // SAFETY: contract guarantees `bytes.ptr` is valid for `bytes.len`.
            unsafe { slice::from_raw_parts(bytes.ptr, bytes.len) }
        };
        match host.new_string(slice) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_string_bytes(cx: RvCx, string: RvValue, out: *mut RvBytes) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("string_bytes out pointer is NULL").raw();
        }
        match host.string_bytes(from_rv(string)) {
            Ok(bytes) => {
                let rv = RvBytes {
                    ptr: if bytes.is_empty() {
                        ptr::null()
                    } else {
                        bytes.as_ptr()
                    },
                    len: bytes.len(),
                };
                // SAFETY: `out` is writable.
                unsafe { out.write(rv) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe {
                    out.write(RvBytes {
                        ptr: ptr::null(),
                        len: 0,
                    });
                }
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_new_table(
    cx: RvCx,
    list_hint: u32,
    field_hint: u32,
    flags: u32,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("new_table out pointer is NULL").raw();
        }
        match host.new_table(list_hint, field_hint, flags) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_mark_list(cx: RvCx, table: RvValue) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        host.mark_list(from_rv(table)).raw()
    })
}

unsafe extern "C" fn c_is_list(cx: RvCx, value: RvValue, out: *mut u32) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("is_list out pointer is NULL").raw();
        }
        match host.is_list(from_rv(value)) {
            Ok(flag) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(u32::from(flag)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(0) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_get(cx: RvCx, object: RvValue, key: RvValue, out: *mut RvValue) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("get out pointer is NULL").raw();
        }
        match host.get(from_rv(object), from_rv(key)) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_get_field(
    cx: RvCx,
    object: RvValue,
    name: RvStr,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("get_field out pointer is NULL").raw();
        }
        // SAFETY: contract guarantees `name` is valid for the call.
        let name = match unsafe { read_str(name) } {
            Ok(n) => n,
            Err(why) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host.misuse(why).raw();
            }
        };
        match host.get_field(from_rv(object), name) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_raw_get(
    cx: RvCx,
    table: RvValue,
    key: RvValue,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("raw_get out pointer is NULL").raw();
        }
        match host.raw_get(from_rv(table), from_rv(key)) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_set(cx: RvCx, object: RvValue, key: RvValue, value: RvValue) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        host.set(from_rv(object), from_rv(key), from_rv(value))
            .raw()
    })
}

unsafe extern "C" fn c_set_field(
    cx: RvCx,
    object: RvValue,
    name: RvStr,
    value: RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        // SAFETY: contract guarantees `name` is valid for the call.
        match unsafe { read_str(name) } {
            Ok(n) => host.set_field(from_rv(object), n, from_rv(value)).raw(),
            Err(why) => host.misuse(why).raw(),
        }
    })
}

unsafe extern "C" fn c_raw_len(cx: RvCx, table: RvValue, out: *mut i64) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("raw_len out pointer is NULL").raw();
        }
        match host.raw_len(from_rv(table)) {
            Ok(len) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(len) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(0) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_set_metatable(cx: RvCx, table: RvValue, metatable: RvValue) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        host.set_metatable(from_rv(table), from_rv(metatable)).raw()
    })
}

unsafe extern "C" fn c_raw_equal(cx: RvCx, a: RvValue, b: RvValue, out: *mut u32) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("raw_equal out pointer is NULL").raw();
        }
        match host.raw_equal(from_rv(a), from_rv(b)) {
            Ok(eq) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(u32::from(eq)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(0) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_iter_begin(cx: RvCx, table: RvValue, out: *mut RvIter) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("iter_begin out pointer is NULL").raw();
        }
        match host.iter_begin(from_rv(table)) {
            Ok(LuaIter(bits)) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(RvIter { bits }) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(RvIter { bits: 0 }) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_iter_next(
    cx: RvCx,
    iter: RvIter,
    key: *mut RvValue,
    value: *mut RvValue,
    done: *mut u32,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if key.is_null()
            || !key.is_aligned()
            || value.is_null()
            || !value.is_aligned()
            || done.is_null()
            || !done.is_aligned()
        {
            return host.misuse("iter_next out pointer is NULL").raw();
        }
        match host.iter_next(LuaIter(iter.bits)) {
            Ok(Some((k, v))) => {
                // SAFETY: out-pointers were checked non-NULL and aligned.
                unsafe {
                    key.write(to_rv(k));
                    value.write(to_rv(v));
                    done.write(0);
                }
                RV_OK
            }
            Ok(None) => {
                // SAFETY: out-pointers were checked non-NULL and aligned.
                unsafe {
                    key.write(to_rv(LuaValue::nil()));
                    value.write(to_rv(LuaValue::nil()));
                    done.write(1);
                }
                RV_OK
            }
            Err(s) => {
                // SAFETY: out-pointers were checked non-NULL and aligned.
                unsafe {
                    key.write(to_rv(LuaValue::nil()));
                    value.write(to_rv(LuaValue::nil()));
                    done.write(1);
                }
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_new_function(
    cx: RvCx,
    info: *const RvFunctionInfo,
    data: *mut c_void,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, plugin| {
        // SAFETY: `info` is checked by `FN_INFO.read` before reading.
        let parsed = unsafe { FN_INFO.read(info) };
        let Ok(info) = parsed else {
            let err = parsed.err().unwrap_or("invalid RvFunctionInfo");
            // SAFETY: `out` is written only when non-NULL and aligned.
            unsafe { write_out(out, to_rv(LuaValue::nil())) };
            return host.misuse(err).raw();
        };
        // Ownership of `data` passes to the Engine on every path from here.
        let guard = Arc::new(DropGuard {
            data: data.expose_provenance(),
            drop_fn: info.drop_fn,
            _plugin: Arc::clone(plugin),
        });
        if out.is_null() || !out.is_aligned() {
            return host.misuse("new_function out pointer is NULL").raw();
        }
        if info.reserved != 0 {
            // SAFETY: `out` is writable.
            unsafe { out.write(to_rv(LuaValue::nil())) };
            return host.misuse(RESERVED).raw();
        }
        // SAFETY: contract guarantees `info.name` is valid for the call.
        let name = match unsafe { read_str(info.name) } {
            Ok(n) if n.len() <= MAX_LINE_BYTES => n,
            Ok(_) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host
                    .misuse("the function name is longer than 1024 bytes")
                    .raw();
            }
            Err(why) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host.misuse(why).raw();
            }
        };
        let cb = wrap_callback(info.call, data.expose_provenance(), Arc::clone(plugin));
        match host.new_function(name, cb, guard) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_call(
    cx: RvCx,
    callee: RvValue,
    args: *const RvValue,
    nargs: usize,
    results: *mut RvValue,
    nresults: usize,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if nargs > MAX_VALUES || nresults > MAX_VALUES {
            return host
                .misuse("more than 255 values passed or requested")
                .raw();
        }
        if nargs > 0 && (args.is_null() || !args.is_aligned()) {
            return host.misuse("call args pointer is NULL or misaligned").raw();
        }
        if nresults > 0 && (results.is_null() || !results.is_aligned()) {
            return host
                .misuse("call results pointer is NULL or misaligned")
                .raw();
        }
        let arg_vals: Vec<LuaValue> = if nargs == 0 {
            Vec::new()
        } else {
            // SAFETY: `args` is non-NULL, aligned, and valid for `nargs`.
            unsafe { slice::from_raw_parts(args, nargs) }
                .iter()
                .copied()
                .map(from_rv)
                .collect()
        };
        match host.call(from_rv(callee), &arg_vals, nresults) {
            Ok(out_vals) => {
                if nresults > 0 {
                    // SAFETY: `results` is non-NULL, aligned, and valid for `nresults`.
                    let dst = unsafe { slice::from_raw_parts_mut(results, nresults) };
                    for (slot, val) in dst.iter_mut().zip(out_vals) {
                        *slot = to_rv(val);
                    }
                }
                RV_OK
            }
            Err(s) => {
                if nresults > 0 {
                    // SAFETY: `results` is non-NULL, aligned, and valid for `nresults`.
                    let dst = unsafe { slice::from_raw_parts_mut(results, nresults) };
                    for slot in dst {
                        *slot = to_rv(LuaValue::nil());
                    }
                }
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_return_values(cx: RvCx, values: *const RvValue, count: usize) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if count > MAX_VALUES {
            return host.misuse("more than 255 return values").raw();
        }
        if count > 0 && (values.is_null() || !values.is_aligned()) {
            return host
                .misuse("return_values pointer is NULL or misaligned")
                .raw();
        }
        let vals: Vec<LuaValue> = if count == 0 {
            Vec::new()
        } else {
            // SAFETY: `values` is non-NULL, aligned, and valid for `count`.
            unsafe { slice::from_raw_parts(values, count) }
                .iter()
                .copied()
                .map(from_rv)
                .collect()
        };
        host.return_values(&vals).raw()
    })
}

/// Validates and builds a [`UserdataSpec`] from a Plugin's static
/// [`RvUserdataType`].
///
/// # Safety
/// `ty` must point to a readable `RvUserdataType` whose `methods` array
/// and strings stay valid for the life of `plugin`.
unsafe fn parse_userdata_spec(
    ty: &RvUserdataType,
    type_id: usize,
    plugin: &Arc<Plugin>,
) -> Result<Arc<UserdataSpec>, &'static str> {
    if ty.user_values > MAX_USER_VALUES {
        return Err("user_values exceeds RV_MAX_USER_VALUES");
    }
    // SAFETY: contract guarantees `ty.name` is valid.
    let name = unsafe { read_str(ty.name) }?;
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err("userdata type name must be 1 to 64 bytes");
    }
    let mut methods = HashMap::with_capacity(ty.method_count);
    if ty.method_count > 0 {
        let longest = isize::MAX as usize / size_of::<RvMethod>();
        if ty.methods.is_null() || !ty.methods.is_aligned() || ty.method_count > longest {
            return Err("userdata methods pointer is NULL or misaligned");
        }
        // SAFETY: `ty.methods` is non-NULL, aligned, and valid for `method_count`.
        let slice = unsafe { slice::from_raw_parts(ty.methods, ty.method_count) };
        for method in slice {
            // SAFETY: contract guarantees `method.name` is valid.
            let m_name = unsafe { read_str(method.name) }?;
            if m_name.is_empty() || m_name.len() > MAX_NAME_BYTES {
                return Err("userdata method name must be 1 to 64 bytes");
            }
            methods.insert(
                m_name.to_owned(),
                wrap_ud_callback(method.call, type_id, Arc::clone(plugin)),
            );
        }
    }
    let opt = |f: Option<RvFunction>| f.map(|cb| wrap_ud_callback(cb, type_id, Arc::clone(plugin)));
    Ok(Arc::new(UserdataSpec {
        id: type_id,
        name: name.to_owned(),
        user_values: ty.user_values,
        methods,
        index: opt(ty.index),
        newindex: opt(ty.newindex),
        tostring: opt(ty.tostring),
        eq: opt(ty.eq),
        lt: opt(ty.lt),
        le: opt(ty.le),
        len: opt(ty.len),
        call: opt(ty.call),
    }))
}

unsafe extern "C" fn c_new_userdata(
    cx: RvCx,
    ty: *const RvUserdataType,
    data: *mut c_void,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, plugin| {
        // SAFETY: `UD_TYPE.read` checks NULL, alignment, and size first.
        let parsed = unsafe { UD_TYPE.read(ty) };
        let Ok(ud_ty) = parsed else {
            let err = parsed.err().unwrap_or("invalid RvUserdataType");
            // SAFETY: `out` is written only when non-NULL and aligned.
            unsafe { write_out(out, to_rv(LuaValue::nil())) };
            return host.misuse(err).raw();
        };
        // Ownership of `data` passes to the Engine on every path from here.
        let guard = Arc::new(DropGuard {
            data: data.expose_provenance(),
            drop_fn: ud_ty.drop_fn,
            _plugin: Arc::clone(plugin),
        });
        if out.is_null() || !out.is_aligned() {
            return host.misuse("new_userdata out pointer is NULL").raw();
        }
        let type_id = ty.addr();
        // SAFETY: `ud_ty` is a validated `RvUserdataType` belonging to `plugin`.
        let spec = match unsafe { parse_userdata_spec(ud_ty, type_id, plugin) } {
            Ok(spec) => spec,
            Err(why) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host.misuse(why).raw();
            }
        };
        match host.new_userdata(spec, data, guard) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_userdata_data(
    cx: RvCx,
    value: RvValue,
    ty: *const RvUserdataType,
    out: *mut *mut c_void,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("userdata_data out pointer is NULL").raw();
        }
        if ty.is_null() || !ty.is_aligned() {
            // SAFETY: `out` is writable.
            unsafe { out.write(ptr::null_mut()) };
            return host.misuse("userdata_data ty pointer is NULL").raw();
        }
        match host.userdata_data(from_rv(value), ty.addr()) {
            Ok(ptr) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(ptr) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(ptr::null_mut()) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_get_user_value(
    cx: RvCx,
    value: RvValue,
    ty: *const RvUserdataType,
    index: u32,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("get_user_value out pointer is NULL").raw();
        }
        // SAFETY: `UD_TYPE.read` checks NULL, alignment, and size.
        let ud_ty = match unsafe { UD_TYPE.read(ty) } {
            Ok(t) => t,
            Err(why) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host.misuse(why).raw();
            }
        };
        match host.get_user_value(from_rv(value), ty.addr(), ud_ty.user_values, index) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_set_user_value(
    cx: RvCx,
    value: RvValue,
    ty: *const RvUserdataType,
    index: u32,
    item: RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        // SAFETY: `UD_TYPE.read` checks NULL, alignment, and size.
        let ud_ty = match unsafe { UD_TYPE.read(ty) } {
            Ok(t) => t,
            Err(why) => return host.misuse(why).raw(),
        };
        host.set_user_value(
            from_rv(value),
            ty.addr(),
            ud_ty.user_values,
            index,
            from_rv(item),
        )
        .raw()
    })
}

unsafe extern "C" fn c_from_json(cx: RvCx, who: RvStr, json: RvStr, out: *mut RvValue) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("from_json out pointer is NULL").raw();
        }
        // SAFETY: contract guarantees `who` and `json` are valid for the call.
        let (who, json) = match (unsafe { read_str(who) }, unsafe { read_str(json) }) {
            (Ok(w), Ok(j)) => (w, j),
            (Err(why), _) | (_, Err(why)) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host.misuse(why).raw();
            }
        };
        match host.from_json(who, json) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}

unsafe extern "C" fn c_to_json(
    cx: RvCx,
    who: RvStr,
    value: RvValue,
    out: *mut RvValue,
) -> RvStatus {
    with_active(cx, RV_ERR_MISUSE, |host, _| {
        if out.is_null() || !out.is_aligned() {
            return host.misuse("to_json out pointer is NULL").raw();
        }
        // SAFETY: contract guarantees `who` is valid for the call.
        let who = match unsafe { read_str(who) } {
            Ok(w) => w,
            Err(why) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                return host.misuse(why).raw();
            }
        };
        match host.to_json(who, from_rv(value)) {
            Ok(v) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(v)) };
                RV_OK
            }
            Err(s) => {
                // SAFETY: `out` is writable.
                unsafe { out.write(to_rv(LuaValue::nil())) };
                s.raw()
            }
        }
    })
}
