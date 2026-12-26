//! End-to-end test of a C Plugin contributing both a native prelude
//! (`RV_PACK_OPEN` + `RvLua`) and a Lua source prelude (`RvPackInfo.lua_prelude`),
//! including a callable userdata with a method and `drop_fn` verified on VM
//! teardown.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use harness_client::TokioTimer;
use runvil::harness::{FindTextPrompt, MemoryRecorder};
use runvil::{Harness, Host, PluginSet, RunSetup};
use runvil_plugin_sys::{
    RV_API_MAJOR, RV_API_MINOR, RV_ERR_UNSUPPORTED, RV_HOST_ATTACH, RV_HOST_DETACH, RV_INTEGER,
    RV_OK, RV_PACK_DELETE, RV_PACK_NEW, RV_PACK_OPEN, RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD,
    RV_RUN_BEGIN, RV_RUN_END, RvCall, RvCx, RvFunctionInfo, RvLoadArgs, RvLua, RvMethod,
    RvPackInfo, RvPackOpenArgs, RvPluginInfo, RvStatus, RvStr, RvUserdataType, RvValue,
};
use runvil_types::OfflineInferenceBroker;

static UD_DROPS: AtomicUsize = AtomicUsize::new(0);

const fn rv_str(s: &'static str) -> RvStr {
    RvStr {
        ptr: s.as_ptr().cast(),
        len: s.len(),
    }
}

#[expect(clippy::cast_possible_truncation, reason = "struct sizes fit in u32")]
const fn sz<T>() -> u32 {
    size_of::<T>() as u32
}

unsafe extern "C" fn double_fn(
    cx: RvCx,
    lua: *const RvLua,
    _data: *mut c_void,
    args: *const RvValue,
    nargs: usize,
) -> RvStatus {
    // SAFETY: `lua` is valid for this callback; `args` has `nargs` elements.
    let lua = unsafe { &*lua };
    if nargs < 1 || args.is_null() {
        // SAFETY: `cx` is active.
        return unsafe { (lua.raise)(cx, rv_str("double expects an integer")) };
    }
    // SAFETY: `nargs >= 1` and `args` is non-NULL.
    let first = unsafe { *args };
    if first.kind != RV_INTEGER {
        // SAFETY: `cx` is active.
        return unsafe { (lua.raise)(cx, rv_str("double expects an integer")) };
    }
    #[expect(clippy::cast_possible_wrap, reason = "i64 bit pattern in u64")]
    let n = first.payload as i64;
    #[expect(clippy::cast_sign_loss, reason = "i64 bit pattern in u64")]
    let res = RvValue {
        kind: RV_INTEGER,
        reserved: 0,
        payload: (n * 2) as u64,
    };
    // SAFETY: `cx` is active and `res` outlives `return_values`.
    unsafe { (lua.return_values)(cx, &raw const res, 1) }
}

unsafe extern "C" fn box_get(
    cx: RvCx,
    lua: *const RvLua,
    data: *mut c_void,
    _args: *const RvValue,
    _nargs: usize,
) -> RvStatus {
    // SAFETY: `lua` is valid and `data` is the `Box<i64>` created in `open`.
    let (lua, val) = unsafe { (&*lua, *data.cast::<i64>()) };
    #[expect(clippy::cast_sign_loss, reason = "i64 bit pattern in u64")]
    let res = RvValue {
        kind: RV_INTEGER,
        reserved: 0,
        payload: val as u64,
    };
    // SAFETY: `cx` is active and `res` outlives `return_values`.
    unsafe { (lua.return_values)(cx, &raw const res, 1) }
}

unsafe extern "C" fn box_call(
    cx: RvCx,
    lua: *const RvLua,
    data: *mut c_void,
    args: *const RvValue,
    nargs: usize,
) -> RvStatus {
    // SAFETY: `lua` is valid and `data` is the `Box<i64>` created in `open`.
    let (lua, base) = unsafe { (&*lua, *data.cast::<i64>()) };
    let add = if nargs >= 2 && !args.is_null() {
        // SAFETY: `nargs >= 2` and `args` is non-NULL.
        let second = unsafe { *args.add(1) };
        #[expect(clippy::cast_possible_wrap, reason = "i64 bit pattern in u64")]
        if second.kind == RV_INTEGER {
            second.payload as i64
        } else {
            0
        }
    } else {
        0
    };
    #[expect(clippy::cast_sign_loss, reason = "i64 bit pattern in u64")]
    let res = RvValue {
        kind: RV_INTEGER,
        reserved: 0,
        payload: (base + add) as u64,
    };
    // SAFETY: `cx` is active and `res` outlives `return_values`.
    unsafe { (lua.return_values)(cx, &raw const res, 1) }
}

unsafe extern "C" fn box_drop(data: *mut c_void) {
    if !data.is_null() {
        // SAFETY: `data` came from `Box::into_raw(Box::new(99_i64))`.
        drop(unsafe { Box::from_raw(data.cast::<i64>()) });
        UD_DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

unsafe extern "C" fn native_prelude_entry(call: *mut RvCall) -> RvStatus {
    // SAFETY: the loader passes a valid `RvCall`.
    let call = unsafe { &mut *call };
    match call.verb {
        RV_PLUGIN_LOAD => {
            // SAFETY: `host` and `args` are valid for `RV_PLUGIN_LOAD`.
            let host = unsafe { &*call.host };
            if (host.api_major, host.api_minor) != (RV_API_MAJOR, RV_API_MINOR) {
                return RV_ERR_UNSUPPORTED;
            }
            // SAFETY: `args` is a valid `RvLoadArgs`.
            let args = unsafe { &*call.args.cast::<RvLoadArgs>() };
            let pinfo = RvPluginInfo {
                size: sz::<RvPluginInfo>(),
                reserved: 0,
                name: rv_str("native-e2e"),
                version: rv_str("1.0.0"),
            };
            // SAFETY: `args.ctx` is the active load context.
            let st = unsafe { (args.describe_plugin)(args.ctx, &raw const pinfo) };
            if st != RV_OK {
                return st;
            }
            let pack = RvPackInfo {
                size: sz::<RvPackInfo>(),
                reserved: 0,
                name: rv_str("acme/native"),
                description: rv_str("Native prelude e2e fixture"),
                lua_prelude: rv_str("local id = ...; native_kit.from_lua = id .. '-lua'"),
            };
            // SAFETY: `args.ctx` is the active load context.
            let st = unsafe { (args.insert_pack)(args.ctx, &raw const pack) };
            if st != RV_OK {
                return st;
            }
            call.plugin = ptr::without_provenance_mut(0x10);
            RV_OK
        }
        RV_HOST_ATTACH | RV_HOST_DETACH | RV_RUN_BEGIN | RV_RUN_END | RV_PLUGIN_UNLOAD
        | RV_PACK_DELETE => RV_OK,
        RV_PACK_NEW => {
            call.pack_run = ptr::without_provenance_mut(0x20);
            RV_OK
        }
        RV_PACK_OPEN => {
            // SAFETY: `args` is a valid `RvPackOpenArgs`.
            let args = unsafe { &*call.args.cast::<RvPackOpenArgs>() };
            // SAFETY: `args.lua` is a valid `RvLua`.
            let lua = unsafe { &*args.lua };
            let cx = args.lua_cx;
            let mut tbl = RvValue {
                kind: 0,
                reserved: 0,
                payload: 0,
            };
            // SAFETY: `cx` is active.
            let st = unsafe { (lua.new_table)(cx, 0, 2, 0, &raw mut tbl) };
            if st != RV_OK {
                return st;
            }
            let fn_info = RvFunctionInfo {
                size: sz::<RvFunctionInfo>(),
                reserved: 0,
                name: rv_str("native_kit.double"),
                call: double_fn,
                drop_fn: None,
            };
            let mut fn_val = RvValue {
                kind: 0,
                reserved: 0,
                payload: 0,
            };
            // SAFETY: `cx` is active.
            let st = unsafe {
                (lua.new_function)(cx, &raw const fn_info, ptr::null_mut(), &raw mut fn_val)
            };
            if st != RV_OK {
                return st;
            }
            // SAFETY: `cx` is active.
            let st = unsafe { (lua.set_field)(cx, tbl, rv_str("double"), fn_val) };
            if st != RV_OK {
                return st;
            }
            let box_methods = [RvMethod {
                name: rv_str("get"),
                call: box_get,
            }];
            let box_type = RvUserdataType {
                size: sz::<RvUserdataType>(),
                user_values: 0,
                name: rv_str("native.Box"),
                methods: box_methods.as_ptr(),
                method_count: box_methods.len(),
                index: None,
                newindex: None,
                tostring: None,
                eq: None,
                lt: None,
                le: None,
                len: None,
                call: Some(box_call),
                drop_fn: Some(box_drop),
            };
            let mut ud_val = RvValue {
                kind: 0,
                reserved: 0,
                payload: 0,
            };
            let boxed = Box::into_raw(Box::new(99_i64)).cast::<c_void>();
            // SAFETY: `cx` is active and `box_type` is valid for the call.
            let st = unsafe { (lua.new_userdata)(cx, &raw const box_type, boxed, &raw mut ud_val) };
            if st != RV_OK {
                return st;
            }
            // SAFETY: `cx` is active.
            let st = unsafe { (lua.set_field)(cx, tbl, rv_str("box"), ud_val) };
            if st != RV_OK {
                return st;
            }
            // SAFETY: `cx` is active.
            unsafe { (lua.set_field)(cx, args.env, rv_str("native_kit"), tbl) }
        }
        _ => RV_ERR_UNSUPPORTED,
    }
}

#[tokio::test]
async fn c_plugin_native_prelude_and_lua_prelude_run_and_drop_userdata_on_vm_teardown() {
    UD_DROPS.store(0, Ordering::SeqCst);
    let source = "\
---
name: native-prelude-e2e
description: calls functions and callable userdata from a C plugin native prelude
runvil: 0
uses:
  - acme/native
---

## First

```lua
assert(native_kit.from_lua == 'native-lua')
assert(native_kit.box:get() == 99)
first_vm = true
```

## Second

```lua
assert(first_vm == nil)
assert(native_kit.double(21) == 42)
assert(native_kit.box:get() == 99)
assert(native_kit.box(10) == 109)
assert(native_kit.from_lua == 'native-lua')
assert(tostring(native_kit.box) == 'native.Box')
assert(getmetatable(native_kit.box) == 'native.Box')
local ok = pcall(function() native_kit.extra = 1 end)
assert(not ok, 'top-level native prelude table must be sealed')
return tostring(native_kit.double(21)) .. ':' .. tostring(native_kit.box(10)) .. ':' .. native_kit.from_lua
```
";
    let (plugins, reports) = PluginSet::builder()
        .with_plugin(native_prelude_entry)
        .build();
    assert!(
        reports.iter().all(|r| r.failures().is_empty()),
        "Plugin load failed: {reports:?}"
    );
    drop(reports);
    let host = Host::builder(FindTextPrompt::new("prompt.md", source))
        .with_plugins(plugins)
        .build();
    let prompt = host.parse("prompt.md").expect("prompt parses");
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(OfflineInferenceBroker),
        Arc::new(TokioTimer),
    );
    let report = Harness::new(Arc::clone(&host), prompt, setup)
        .run()
        .await
        .expect("run finishes");
    assert_eq!(report.result.expect("run succeeds"), "42:109:native-lua");
    assert_eq!(
        UD_DROPS.load(Ordering::SeqCst),
        2,
        "userdata drop_fn must run once when the section VM tears down"
    );
}
