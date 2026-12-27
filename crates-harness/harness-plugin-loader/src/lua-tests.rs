use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use runvil_plugin_sys::{
    RV_API_MAJOR, RV_API_MINOR, RV_ERR_MISUSE, RV_ERR_UNSUPPORTED, RV_HOST_ATTACH, RV_HOST_DETACH,
    RV_OK, RV_PACK_DELETE, RV_PACK_NEW, RV_PACK_OPEN, RV_PACK_PREPARE, RV_PLUGIN_LOAD,
    RV_PLUGIN_UNLOAD, RV_RUN_BEGIN, RV_RUN_END, RvAttachArgs, RvBytes, RvCall, RvCx,
    RvFunctionInfo, RvLoadArgs, RvLua, RvMethod, RvPackInfo, RvPackNewArgs, RvPackOpenArgs,
    RvPluginInfo, RvRunBeginArgs, RvStatus, RvStr, RvUserdataType, RvValue,
};
use runvil_prelude::{
    LuaIter, LuaKind, LuaMark, LuaStatus, LuaValue, NativeCallback, PreludeFrame, PreludeOps,
    UserdataSpec, open_native_prelude,
};
use runvil_types::PackId;

use crate::plugin::{HostResources, load_plugin};

struct MockVm {
    cx_bits: u64,
    error: String,
    strings: Vec<Vec<u8>>,
    fields: HashMap<(u64, String), LuaValue>,
    functions: Vec<(String, NativeCallback, Arc<dyn Send + Sync>)>,
    userdata: Vec<(Arc<UserdataSpec>, usize, Arc<dyn Send + Sync>)>,
    returns: Vec<LuaValue>,
}

impl MockVm {
    fn new(cx_bits: u64) -> Self {
        Self {
            cx_bits,
            error: String::new(),
            strings: Vec::new(),
            fields: HashMap::new(),
            functions: Vec::new(),
            userdata: Vec::new(),
            returns: Vec::new(),
        }
    }
}

impl PreludeOps for MockVm {
    fn cx_bits(&self) -> u64 {
        self.cx_bits
    }

    fn misuse(&mut self, message: &str) -> LuaStatus {
        message.clone_into(&mut self.error);
        LuaStatus::ErrMisuse
    }

    fn raise(&mut self, message: &str) -> LuaStatus {
        message.clone_into(&mut self.error);
        LuaStatus::ErrLua
    }

    fn error_message(&mut self) -> Result<&str, LuaStatus> {
        Ok(&self.error)
    }

    fn clear_error(&mut self) -> LuaStatus {
        self.error.clear();
        LuaStatus::Ok
    }

    fn check_cancel(&mut self) -> LuaStatus {
        LuaStatus::Ok
    }

    fn mark(&mut self) -> Result<LuaMark, LuaStatus> {
        Ok(LuaMark(self.strings.len() as u64))
    }

    fn release_to(&mut self, mark: LuaMark) -> LuaStatus {
        #[expect(clippy::cast_possible_truncation, reason = "test arena fits in usize")]
        self.strings.truncate(mark.0 as usize);
        LuaStatus::Ok
    }

    fn new_string(&mut self, bytes: &[u8]) -> Result<LuaValue, LuaStatus> {
        let id = self.strings.len() as u64;
        self.strings.push(bytes.to_vec());
        Ok(LuaValue {
            kind: LuaKind::String.raw(),
            reserved: 0,
            payload: id,
        })
    }

    fn string_bytes(&mut self, value: LuaValue) -> Result<&[u8], LuaStatus> {
        #[expect(clippy::cast_possible_truncation, reason = "test arena fits in usize")]
        Ok(self
            .strings
            .get(value.payload as usize)
            .ok_or(LuaStatus::ErrMisuse)?)
    }

    fn new_table(&mut self, _: u32, _: u32, _: u32) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue {
            kind: LuaKind::Table.raw(),
            reserved: 0,
            payload: 10,
        })
    }

    fn mark_list(&mut self, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn is_list(&mut self, _: LuaValue) -> Result<bool, LuaStatus> {
        Ok(false)
    }

    fn get(&mut self, _: LuaValue, _: LuaValue) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::nil())
    }

    fn get_field(&mut self, object: LuaValue, name: &str) -> Result<LuaValue, LuaStatus> {
        Ok(self
            .fields
            .get(&(object.payload, name.to_owned()))
            .copied()
            .unwrap_or_else(LuaValue::nil))
    }

    fn raw_get(&mut self, _: LuaValue, _: LuaValue) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::nil())
    }

    fn set(&mut self, _: LuaValue, _: LuaValue, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus {
        self.fields.insert((object.payload, name.to_owned()), value);
        LuaStatus::Ok
    }

    fn raw_len(&mut self, _: LuaValue) -> Result<i64, LuaStatus> {
        Ok(0)
    }

    fn set_metatable(&mut self, _: LuaValue, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn raw_equal(&mut self, a: LuaValue, b: LuaValue) -> Result<bool, LuaStatus> {
        Ok(a == b)
    }

    fn iter_begin(&mut self, _: LuaValue) -> Result<LuaIter, LuaStatus> {
        Ok(LuaIter(1))
    }

    fn iter_next(&mut self, _: LuaIter) -> Result<Option<(LuaValue, LuaValue)>, LuaStatus> {
        Ok(None)
    }

    fn new_function(
        &mut self,
        name: &str,
        callback: NativeCallback,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        let id = self.functions.len() as u64;
        self.functions.push((name.to_owned(), callback, drop_guard));
        Ok(LuaValue {
            kind: LuaKind::Function.raw(),
            reserved: 0,
            payload: id,
        })
    }

    fn call(
        &mut self,
        _: LuaValue,
        _: &[LuaValue],
        nresults: usize,
    ) -> Result<Vec<LuaValue>, LuaStatus> {
        Ok(vec![LuaValue::nil(); nresults])
    }

    fn return_values(&mut self, values: &[LuaValue]) -> LuaStatus {
        self.returns = values.to_vec();
        LuaStatus::Ok
    }

    fn new_userdata(
        &mut self,
        spec: Arc<UserdataSpec>,
        data: *mut c_void,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        let id = self.userdata.len() as u64;
        self.userdata
            .push((spec, data.expose_provenance(), drop_guard));
        Ok(LuaValue {
            kind: LuaKind::UserData.raw(),
            reserved: 0,
            payload: id,
        })
    }

    fn userdata_data(&mut self, value: LuaValue, type_id: usize) -> Result<*mut c_void, LuaStatus> {
        #[expect(clippy::cast_possible_truncation, reason = "test arena fits in usize")]
        let (spec, data, _) = self
            .userdata
            .get(value.payload as usize)
            .ok_or(LuaStatus::ErrType)?;
        if spec.id != type_id {
            return Err(LuaStatus::ErrType);
        }
        Ok(ptr::with_exposed_provenance_mut(*data))
    }

    fn get_user_value(
        &mut self,
        _: LuaValue,
        _: usize,
        _: u32,
        _: u32,
    ) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::nil())
    }

    fn set_user_value(&mut self, _: LuaValue, _: usize, _: u32, _: u32, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn from_json(&mut self, _: &str, _: &str) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::null())
    }

    fn to_json(&mut self, _: &str, _: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.new_string(b"null")
    }
}

static EVENTS: [AtomicUsize; 3] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];
static NEXT_EVENT: AtomicUsize = AtomicUsize::new(1);

const fn c_str(s: &'static str) -> RvStr {
    RvStr {
        ptr: s.as_ptr().cast(),
        len: s.len(),
    }
}

unsafe extern "C" fn drop_fn_data(data: *mut c_void) {
    assert_eq!(data.addr(), 0x5150);
    EVENTS[0].store(NEXT_EVENT.fetch_add(1, Ordering::SeqCst), Ordering::SeqCst);
}

unsafe extern "C" fn drop_ud_data(data: *mut c_void) {
    assert_eq!(data.addr(), 0x6260);
    EVENTS[1].store(NEXT_EVENT.fetch_add(1, Ordering::SeqCst), Ordering::SeqCst);
}

unsafe extern "C" fn c_double(
    cx: RvCx,
    lua: *const RvLua,
    data: *mut c_void,
    args: *const RvValue,
    nargs: usize,
) -> RvStatus {
    assert_eq!(data.addr(), 0x5150);
    assert_eq!(nargs, 1);
    // SAFETY: `lua` and `args` come from `wrap_callback` in this crate.
    let (vtable, first_arg) = unsafe { (&*lua, *args) };
    // Stale/foreign `RvCx` inside an active callback must be rejected.
    let mut dummy = RvValue {
        kind: 0,
        reserved: 0,
        payload: 0,
    };
    // SAFETY: `vtable` and `dummy` are valid pointers for this test call.
    let foreign = unsafe {
        (vtable.new_string)(
            RvCx {
                bits: cx.bits ^ 0xff,
            },
            RvBytes {
                ptr: b"x".as_ptr(),
                len: 1,
            },
            &raw mut dummy,
        )
    };
    assert_eq!(foreign, RV_ERR_MISUSE);

    let doubled = RvValue {
        kind: first_arg.kind,
        reserved: 0,
        payload: (first_arg.payload.cast_signed() * 2).cast_unsigned(),
    };
    // SAFETY: `doubled` is a valid 1-element `RvValue` slice.
    unsafe { (vtable.return_values)(cx, &raw const doubled, 1) }
}

unsafe extern "C" fn c_ud_read(
    cx: RvCx,
    lua: *const RvLua,
    data: *mut c_void,
    _args: *const RvValue,
    nargs: usize,
) -> RvStatus {
    assert_eq!(data.addr(), 0x6260);
    assert_eq!(nargs, 1);
    let out = RvValue {
        kind: LuaKind::Integer.raw(),
        reserved: 0,
        payload: 99,
    };
    // SAFETY: `lua` and `out` are valid for the call.
    unsafe { ((*lua).return_values)(cx, &raw const out, 1) }
}

struct SyncMethods([RvMethod; 1]);
// SAFETY: points only to `'static` string bytes and function pointers.
unsafe impl Sync for SyncMethods {}

struct SyncUserdataType(RvUserdataType);
// SAFETY: points only to `'static` string bytes, `UD_METHODS`, and function pointers.
unsafe impl Sync for SyncUserdataType {}

static UD_METHODS: SyncMethods = SyncMethods([RvMethod {
    name: c_str("read"),
    call: c_ud_read,
}]);

#[expect(
    clippy::cast_possible_truncation,
    reason = "RvUserdataType fits in u32"
)]
static BOX_TYPE: SyncUserdataType = SyncUserdataType(RvUserdataType {
    size: size_of::<RvUserdataType>() as u32,
    user_values: 0,
    name: c_str("demo.Box"),
    methods: UD_METHODS.0.as_ptr(),
    method_count: 1,
    drop_fn: Some(drop_ud_data),
    index: None,
    newindex: None,
    tostring: None,
    eq: None,
    lt: None,
    le: None,
    len: None,
    call: None,
});

unsafe extern "C" fn vm_free_prelude_entry(call: *mut RvCall) -> RvStatus {
    // SAFETY: loader passes a valid `RvCall` for every verb.
    let c = unsafe { &mut *call };
    match c.verb {
        RV_PLUGIN_LOAD => {
            // SAFETY: `c.host` and `c.args` are valid during `RV_PLUGIN_LOAD`.
            let host = unsafe { &*c.host };
            if (host.api_major, host.api_minor) != (RV_API_MAJOR, RV_API_MINOR) {
                return RV_ERR_UNSUPPORTED;
            }
            // SAFETY: `c.args` points to `RvLoadArgs` during `RV_PLUGIN_LOAD`.
            let load = unsafe { &*(c.args.cast::<RvLoadArgs>()) };
            #[expect(clippy::cast_possible_truncation, reason = "struct sizes fit in u32")]
            let info = RvPluginInfo {
                size: size_of::<RvPluginInfo>() as u32,
                reserved: 0,
                name: c_str("vm_free"),
                version: c_str("0.1.0"),
            };
            #[expect(clippy::cast_possible_truncation, reason = "struct sizes fit in u32")]
            let pack = RvPackInfo {
                size: size_of::<RvPackInfo>() as u32,
                reserved: 0,
                name: c_str("acme/kit"),
                description: c_str("VM-free native prelude fixture"),
                lua_prelude: c_str(""),
            };
            // SAFETY: `load` callbacks are valid during `RV_PLUGIN_LOAD`.
            unsafe {
                assert_eq!((load.describe_plugin)(load.ctx, &raw const info), RV_OK);
                assert_eq!((load.insert_pack)(load.ctx, &raw const pack), RV_OK);
            }
            c.plugin = ptr::without_provenance_mut(1);
            RV_OK
        }
        RV_PLUGIN_UNLOAD => {
            EVENTS[2].store(NEXT_EVENT.fetch_add(1, Ordering::SeqCst), Ordering::SeqCst);
            RV_OK
        }
        RV_HOST_ATTACH => {
            // SAFETY: `c.args` points to `RvAttachArgs` during `RV_HOST_ATTACH`.
            let _ = unsafe { &*(c.args.cast::<RvAttachArgs>()) };
            RV_OK
        }
        RV_HOST_DETACH | RV_RUN_END | RV_PACK_PREPARE | RV_PACK_DELETE => RV_OK,
        RV_RUN_BEGIN => {
            // SAFETY: `c.args` points to `RvRunBeginArgs` during `RV_RUN_BEGIN`.
            let _ = unsafe { &*(c.args.cast::<RvRunBeginArgs>()) };
            RV_OK
        }
        RV_PACK_NEW => {
            // SAFETY: `c.args` points to `RvPackNewArgs` during `RV_PACK_NEW`.
            let _ = unsafe { &*(c.args.cast::<RvPackNewArgs>()) };
            c.pack_run = ptr::without_provenance_mut(2);
            RV_OK
        }
        RV_PACK_OPEN => {
            // SAFETY: `c.args` points to `RvPackOpenArgs` during `RV_PACK_OPEN`.
            let open = unsafe { &*(c.args.cast::<RvPackOpenArgs>()) };
            // SAFETY: `open.lua` points to `RV_LUA` for the call.
            let lua = unsafe { &*open.lua };

            // Foreign token must be rejected without mutating state.
            let mut bad = RvValue {
                kind: 0,
                reserved: 0,
                payload: 0,
            };
            // SAFETY: `lua` and `bad` are valid pointers for this test call.
            let foreign = unsafe {
                (lua.new_table)(
                    RvCx {
                        bits: open.lua_cx.bits + 1,
                    },
                    0,
                    0,
                    0,
                    &raw mut bad,
                )
            };
            assert_eq!(foreign, RV_ERR_MISUSE);

            #[expect(clippy::cast_possible_truncation, reason = "struct size fits in u32")]
            let fn_info = RvFunctionInfo {
                size: size_of::<RvFunctionInfo>() as u32,
                reserved: 0,
                name: c_str("kit.double"),
                call: c_double,
                drop_fn: Some(drop_fn_data),
            };
            let mut fn_val = RvValue {
                kind: 0,
                reserved: 0,
                payload: 0,
            };
            let mut ud_val = RvValue {
                kind: 0,
                reserved: 0,
                payload: 0,
            };
            // SAFETY: `open.lua_cx` is the active frame; pointers are valid.
            unsafe {
                assert_eq!(
                    (lua.new_function)(
                        open.lua_cx,
                        &raw const fn_info,
                        ptr::without_provenance_mut(0x5150),
                        &raw mut fn_val,
                    ),
                    RV_OK
                );
                assert_eq!(
                    (lua.set_field)(open.lua_cx, open.env, c_str("double"), fn_val),
                    RV_OK
                );
                assert_eq!(
                    (lua.new_userdata)(
                        open.lua_cx,
                        &raw const BOX_TYPE.0,
                        ptr::without_provenance_mut(0x6260),
                        &raw mut ud_val,
                    ),
                    RV_OK
                );
                assert_eq!(
                    (lua.set_field)(open.lua_cx, open.env, c_str("box"), ud_val),
                    RV_OK
                );
            }
            RV_OK
        }
        _ => RV_ERR_UNSUPPORTED,
    }
}

#[test]
fn native_prelude_bridge_runs_without_lua_vm_enforces_frame_tokens_and_drops_before_unload() {
    for slot in &EVENTS {
        slot.store(0, Ordering::SeqCst);
    }
    NEXT_EVENT.store(1, Ordering::SeqCst);

    let mut mock = MockVm::new(404);
    let env = LuaValue {
        kind: LuaKind::Table.raw(),
        reserved: 0,
        payload: 1,
    };
    let pack_id = PackId::parse("kit").unwrap();

    {
        let plugin = load_plugin(vm_free_prelude_entry).expect("fixture loads");
        let attached = plugin.attach().expect("attaches");
        let run = attached
            .begin_run(HostResources::new())
            .expect("begins run");
        let pack = run.new_pack("acme/kit").expect("creates Pack");
        let opener = pack.native_prelude().expect("C Pack provides opener");

        // Drop the Pack, RunHandle, Attachment, and local `Arc<Plugin>` before
        // opening/invoking callbacks so only the opener and registered
        // callbacks/userdata keep the Plugin loaded!
        drop(pack);
        drop(run);
        drop(attached);
        drop(plugin);

        let mut frame = PreludeFrame::new(&mut mock);
        open_native_prelude(&opener, &mut frame, env, &pack_id)
            .expect("RV_PACK_OPEN succeeds against MockVm");
        drop(opener);
    }

    // `Plugin` must NOT unload yet because `mock.functions` and `mock.userdata`
    // hold `DropGuard`s keeping `Arc<Plugin>` alive.
    assert_eq!(EVENTS[2].load(Ordering::SeqCst), 0);

    // Invoke the registered C function (`kit.double`) through `MockVm`.
    let fn_cb = Arc::clone(&mock.functions[0].1);
    {
        let mut frame = PreludeFrame::new(&mut mock);
        let status = fn_cb(&mut frame, &[LuaValue::integer(21)]);
        assert_eq!(status, LuaStatus::Ok);
    }
    assert_eq!(mock.returns, vec![LuaValue::integer(42)]);

    // Invoke the registered C userdata method (`box:read`) with valid and wrong receiver.
    let ud_handle = mock
        .fields
        .get(&(1, "box".to_owned()))
        .copied()
        .expect("box field installed");
    let read_cb = Arc::clone(mock.userdata[0].0.methods.get("read").unwrap());
    {
        let mut frame = PreludeFrame::new(&mut mock);
        assert_eq!(read_cb(&mut frame, &[]), LuaStatus::ErrMisuse);
        assert_eq!(
            read_cb(&mut frame, &[LuaValue::integer(1)]),
            LuaStatus::ErrType
        );
        assert_eq!(read_cb(&mut frame, &[ud_handle]), LuaStatus::Ok);
    }
    assert_eq!(mock.returns, vec![LuaValue::integer(99)]);

    // Dropping `MockVm` drops both `DropGuard`s first (`drop_fn_data`,
    // `drop_ud_data`) and only then runs `RV_PLUGIN_UNLOAD`!
    drop(fn_cb);
    drop(read_cb);
    drop(mock);

    let fn_drop_order = EVENTS[0].load(Ordering::SeqCst);
    let ud_drop_order = EVENTS[1].load(Ordering::SeqCst);
    let unload_order = EVENTS[2].load(Ordering::SeqCst);
    assert!(fn_drop_order > 0 && ud_drop_order > 0 && unload_order > 0);
    assert!(
        fn_drop_order < unload_order && ud_drop_order < unload_order,
        "Plugin unload ({unload_order}) must run strictly after C drop callbacks ({fn_drop_order}, {ud_drop_order})"
    );
}
