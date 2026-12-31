//! Handle-based Lua bridge for Pack native preludes, built around [`LuaHost`].
//!
//! Reach for this module when running a Pack's native prelude opener inside a
//! section VM or implementing [`PreludeOps`] over an `mlua::Lua` state. For
//! ordinary Lua-source preludes, use [`crate::install_preludes`]
//! instead; for Plugin-side code that must stay independent of any Lua VM,
//! use `runvil_prelude` directly rather than linking `runvil-lua`.
//!
//! A Pack's native prelude runs once per section VM in the Pack's prelude
//! environment table `env`, before any Lua source prelude runs in that same
//! environment. [`LuaHost::run_open`] creates one call frame over the VM and
//! hands the caller a [`LuaHost`] plus a [`LuaValue`] handle for `env`. Every
//! value operation validates handles against the active frame, preserves the
//! Engine's list metatable and Engine view protections, walks tables in
//! deterministic `pairs` order, catches Lua errors, and catches Rust panics
//! inside closures created by [`LuaHost::new_function`] before they unwind
//! across FFI.
//!
//! The caller creates the `env` table and installs globals after the opener
//! returns. Everything else - handle lifetime tracking, sticky fatal errors
//! for memory limits and cancellation, deterministic key sorting, and drop
//! guard retention for native functions and userdata - happens automatically
//! inside [`LuaHost`].
//!
//! Scalar values (`nil`, `json.null`, booleans, integers, numbers, and light
//! userdata) live inline in [`LuaValue`]. Strings, tables, functions,
//! userdata, and opaque Lua values stay in the frame's arena and remain valid
//! until released with [`LuaHost::release_to`] or the end of the call frame.
//!
//! For the VM-independent wire types and trait contract, this module
//! re-exports [`LuaIter`], [`LuaKind`], [`LuaMark`], [`LuaStatus`],
//! [`LuaValue`], [`NativeCallback`], [`PreludeFrame`], [`PreludeOps`], and
//! [`UserdataSpec`] from `runvil_prelude`.

use std::ffi::c_void;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{
    Function, LightUserData, Lua, LuaSerdeExt, MetaMethod, MultiValue, ObjectLike, Table, UserData,
    UserDataMethods, Value,
};
pub use runvil_prelude::{
    LuaIter, LuaKind, LuaMark, LuaStatus, LuaValue, NativeCallback, PreludeFrame, PreludeOps,
    UserdataSpec,
};
use runvil_types::{Error, ErrorCode};

use crate::error::{self, author_refusal, make_lua_runtime_error, root_text};
use crate::hardening::CancelHook;
use crate::json::{json_of_text, to_json};
use crate::order::{self, FirstRefusal, WalkPlace};
use crate::proxy::{Unsealed, unseal, view_data};

/// Maximum number of values passed to or returned from a single native call.
///
/// Matches `runvil_prelude::MAX_VALUES`. Enforced by [`LuaHost::call`] (on
/// both argument count and `nresults`), by [`LuaHost::return_values`], and on
/// arguments passed from Lua into closures or userdata callbacks created
/// through `create_native_function`, [`LuaHost::new_function`], or
/// [`LuaHost::new_userdata`].
pub const MAX_VALUES: usize = 255;

/// Maximum number of GC-traced Lua user-value slots per userdata instance.
///
/// Matches `runvil_prelude::MAX_USER_VALUES`. Enforced by
/// [`LuaHost::new_userdata`], [`LuaHost::get_user_value`], and
/// [`LuaHost::set_user_value`].
pub const MAX_USER_VALUES: u32 = 4;

/// Maximum byte length allowed for diagnostic labels, function names, and
/// raised error messages.
///
/// Matches `runvil_prelude::MAX_LINE_BYTES`. Enforced by [`LuaHost::raise`],
/// [`LuaHost::new_function`] (`name`), [`LuaHost::from_json`] (`who`), and
/// [`LuaHost::to_json`] (`who`). [`LuaHost::misuse`] does not cap its message
/// length.
pub const MAX_LINE_BYTES: usize = 1024;

/// Maximum byte length allowed for a userdata type name.
///
/// Matches `runvil_prelude::MAX_NAME_BYTES`. Enforced by
/// [`LuaHost::new_userdata`], which also rejects empty names.
pub const MAX_NAME_BYTES: usize = 64;

const _: () = {
    assert!(MAX_VALUES == runvil_prelude::MAX_VALUES);
    assert!(MAX_USER_VALUES == runvil_prelude::MAX_USER_VALUES);
    assert!(MAX_LINE_BYTES == runvil_prelude::MAX_LINE_BYTES);
    assert!(MAX_NAME_BYTES == runvil_prelude::MAX_NAME_BYTES);
};

/// Maximum bytes accepted by `from_json`.
const JSON_INPUT_LIMIT: usize = 8_388_608;

/// Returns the protected type name of a [`PackUserdata`] instance for
/// `getmetatable(u)`, or `None` for any other value.
pub(crate) fn userdata_type_name(value: &Value) -> Option<String> {
    let Value::UserData(ud) = value else {
        return None;
    };
    ud.borrow::<PackUserdata>()
        .ok()
        .map(|held| held.spec.name.clone())
}

/// A userdata instance stored inside `mlua`, pairing the Plugin's raw
/// `data` pointer and its drop guard (which also holds `Arc<Plugin>` until
/// after `drop_fn(data)` runs) with the type's `spec`.
struct PackUserdata {
    spec: Arc<UserdataSpec>,
    data: usize,
    _drop_guard: Arc<dyn Send + Sync>,
}

fn ud_spec_of(value: &Value) -> Option<Arc<UserdataSpec>> {
    let Value::UserData(ud) = value else {
        return None;
    };
    ud.borrow::<PackUserdata>()
        .ok()
        .map(|held| Arc::clone(&held.spec))
}

fn run_ud_callback_multi(
    lua: &Lua,
    cb: &NativeCallback,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    let f = create_native_function(lua, Arc::clone(cb), None)?;
    f.call::<MultiValue>(args)
}

fn run_ud_callback_1(lua: &Lua, cb: &NativeCallback, args: MultiValue) -> mlua::Result<Value> {
    let mut mv = run_ud_callback_multi(lua, cb, args)?;
    Ok(mv.pop_front().unwrap_or(Value::Nil))
}

impl UserData for PackUserdata {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_function(MetaMethod::Index, |lua, (ud_val, key): (Value, Value)| {
            let Some(spec) = ud_spec_of(&ud_val) else {
                return Err(author_refusal("expected userdata".to_owned()));
            };
            if let Value::String(ref s) = key
                && let Ok(name) = s.to_str()
                && let Some(cb) = spec.methods.get(&*name)
            {
                let cb = Arc::clone(cb);
                let type_id = spec.id;
                let type_name = spec.name.clone();
                let m_name = name.to_owned();
                let wrapped: NativeCallback = Arc::new(move |cx, args| {
                    let Some(&first) = args.first() else {
                        return cx
                            .raise(&format!("{type_name}.{m_name} expects {type_name} as self"));
                    };
                    if cx.userdata_data(first, type_id).is_err() {
                        return cx
                            .raise(&format!("{type_name}.{m_name} expects {type_name} as self"));
                    }
                    cb(cx, args)
                });
                let f = create_native_function(lua, wrapped, None)?;
                return Ok(Value::Function(f));
            }
            if let Some(index_cb) = &spec.index {
                return run_ud_callback_1(lua, index_cb, MultiValue::from_vec(vec![ud_val, key]));
            }
            Ok(Value::Nil)
        });

        methods.add_meta_function(
            MetaMethod::NewIndex,
            |lua, (ud_val, key, val): (Value, Value, Value)| {
                let Some(spec) = ud_spec_of(&ud_val) else {
                    return Err(author_refusal("expected userdata".to_owned()));
                };
                if let Some(newindex_cb) = &spec.newindex {
                    let _ = run_ud_callback_1(
                        lua,
                        newindex_cb,
                        MultiValue::from_vec(vec![ud_val, key, val]),
                    )?;
                    return Ok(());
                }
                Err(author_refusal(format!("{} is read-only", spec.name)))
            },
        );

        methods.add_meta_function(MetaMethod::ToString, |lua, ud_val: Value| {
            let Some(spec) = ud_spec_of(&ud_val) else {
                return Err(author_refusal("expected userdata".to_owned()));
            };
            if let Some(ts_cb) = &spec.tostring {
                return run_ud_callback_1(lua, ts_cb, MultiValue::from_vec(vec![ud_val]));
            }
            Ok(Value::String(lua.create_string(&spec.name)?))
        });

        methods.add_meta_function(MetaMethod::Len, |lua, ud_val: Value| {
            let Some(spec) = ud_spec_of(&ud_val) else {
                return Err(author_refusal("expected userdata".to_owned()));
            };
            if let Some(len_cb) = &spec.len {
                return run_ud_callback_1(lua, len_cb, MultiValue::from_vec(vec![ud_val]));
            }
            Err(author_refusal(format!(
                "attempt to get length of a {} value",
                spec.name
            )))
        });

        methods.add_meta_function(MetaMethod::Call, |lua, args: MultiValue| {
            let Some(ud_val) = args.front().cloned() else {
                return Err(author_refusal("expected userdata".to_owned()));
            };
            let Some(spec) = ud_spec_of(&ud_val) else {
                return Err(author_refusal("expected userdata".to_owned()));
            };
            if let Some(call_cb) = &spec.call {
                return run_ud_callback_multi(lua, call_cb, args);
            }
            Err(author_refusal(format!(
                "attempt to call a {} value",
                spec.name
            )))
        });

        methods.add_meta_function(MetaMethod::Eq, |lua, (lhs, rhs): (Value, Value)| {
            let (Some(l_spec), Some(r_spec)) = (ud_spec_of(&lhs), ud_spec_of(&rhs)) else {
                return Ok(false);
            };
            if l_spec.id != r_spec.id {
                return Ok(false);
            }
            if let Some(eq_cb) = &l_spec.eq {
                let v = run_ud_callback_1(lua, eq_cb, MultiValue::from_vec(vec![lhs, rhs]))?;
                return Ok(!matches!(v, Value::Nil | Value::Boolean(false)));
            }
            Ok(match (&lhs, &rhs) {
                (Value::UserData(a), Value::UserData(b)) => a.to_pointer() == b.to_pointer(),
                _ => false,
            })
        });

        methods.add_meta_function(MetaMethod::Lt, |lua, (lhs, rhs): (Value, Value)| {
            let (Some(l_spec), Some(r_spec)) = (ud_spec_of(&lhs), ud_spec_of(&rhs)) else {
                return Err(author_refusal("attempt to compare userdata".to_owned()));
            };
            if l_spec.id == r_spec.id
                && let Some(lt_cb) = &l_spec.lt
            {
                let v = run_ud_callback_1(lua, lt_cb, MultiValue::from_vec(vec![lhs, rhs]))?;
                return Ok(!matches!(v, Value::Nil | Value::Boolean(false)));
            }
            Err(author_refusal(format!(
                "attempt to compare {} with {}",
                l_spec.name, r_spec.name
            )))
        });

        methods.add_meta_function(MetaMethod::Le, |lua, (lhs, rhs): (Value, Value)| {
            let (Some(l_spec), Some(r_spec)) = (ud_spec_of(&lhs), ud_spec_of(&rhs)) else {
                return Err(author_refusal("attempt to compare userdata".to_owned()));
            };
            if l_spec.id == r_spec.id
                && let Some(le_cb) = &l_spec.le
            {
                let v = run_ud_callback_1(lua, le_cb, MultiValue::from_vec(vec![lhs, rhs]))?;
                return Ok(!matches!(v, Value::Nil | Value::Boolean(false)));
            }
            Err(author_refusal(format!(
                "attempt to compare {} with {}",
                l_spec.name, r_spec.name
            )))
        });
    }
}

/// Handles, iterators and frames share a sequence across VMs. A mark
/// identifies a surviving prefix of a frame by its last token, tagged
/// with the high bit so it cannot be passed back as a handle.
const MARK_TAG: u64 = 1 << 63;
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Only uniqueness and increasing order are needed. The frame owns
/// its entries and never publishes them through this counter.
fn issue_token(next: &AtomicU64) -> mlua::Result<u64> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
        (id < MARK_TAG).then(|| id + 1)
    })
    .map_err(|_| mlua::Error::RuntimeError("native Lua token space exhausted".to_owned()))
}

/// One slot in a call's table-backed handle arena.
struct ArenaSlot {
    token: u64,
    kind: LuaKind,
    /// Cached bytes for `LuaKind::String` so `string_bytes` borrows them
    /// for the life of the handle without dangling.
    string_bytes: Option<Box<[u8]>>,
}

/// Keep the token for repeated end checks, but pin Lua tables only
/// while keys remain to inspect.
struct ActiveIter {
    token: u64,
    snapshot: Option<Snapshot>,
}

struct Snapshot {
    data: Table,
    keys: Table,
    count: usize,
    at: usize,
}

impl ActiveIter {
    fn next_live(&mut self) -> mlua::Result<Option<(Value, Value)>> {
        let Some(walk) = &mut self.snapshot else {
            return Ok(None);
        };
        // Read through the captured keys. Commit progress only after
        // both lookups succeed, so an error leaves the cursor intact.
        let mut at = walk.at;
        while at <= walk.count {
            let key: Value = walk.keys.raw_get(at)?;
            let val: Value = walk.data.raw_get(&key)?;
            at += 1;
            if !val.is_nil() {
                if at > walk.count {
                    self.snapshot = None;
                } else {
                    walk.at = at;
                }
                return Ok(Some((key, val)));
            }
        }
        self.snapshot = None;
        Ok(None)
    }
}

/// Held error on a [`LuaHost`] call frame.
#[derive(Clone)]
struct HeldError {
    status: LuaStatus,
    message: String,
    lua_error: Option<mlua::Error>,
}

/// Nested calls in one VM share fatal errors.
#[derive(Default)]
struct VmErrors {
    fatal: Option<mlua::Error>,
}

/// One active native prelude or native function call frame over a section
/// VM's [`Lua`] state.
///
/// One `LuaHost` owns a table-backed handle arena for non-scalar Lua values
/// created or retrieved during a single call, plus a list of active
/// deterministic table iterators ([`LuaIter`]) and one held error slot.
/// Handles and iterators belong strictly to this frame and are rejected with
/// [`LuaStatus::ErrMisuse`] if passed to another frame, including nested
/// calls on the same VM.
///
/// Use [`LuaHost::run_open`] to open a frame for a Pack's native prelude
/// initializer (`RV_PACK_OPEN`). Native Lua closures created with
/// [`LuaHost::new_function`] open their own frames automatically when Lua
/// calls them, so callers never construct `LuaHost` directly.
///
/// Fatal errors - memory quota exhaustion and execution cancellation - are
/// shared across nested frames on the same VM through an internal slot. Once
/// recorded, a fatal error stays sticky for the active frame (and any nested
/// frames while open): [`LuaHost::clear_error`] leaves it in place, and
/// subsequent operations return [`LuaStatus::ErrFatal`]. Exiting
/// [`LuaHost::run_open`] or a native callback consumes the VM's shared fatal
/// slot via `take_fatal`.
///
/// The frame borrows the VM's [`Lua`] state for `'lua` and releases its
/// arena table when dropped, allowing Lua's garbage collector to reclaim
/// unreferenced objects.
pub struct LuaHost<'lua> {
    lua: &'lua Lua,
    cx_bits: u64,
    in_open: bool,
    arena_table: Table,
    slots: Vec<ArenaSlot>,
    iters: Vec<ActiveIter>,
    held_error: Option<HeldError>,
    returns: Vec<Value>,
    errors: Arc<Mutex<VmErrors>>,
}

impl fmt::Debug for LuaHost<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LuaHost")
            .field("cx_bits", &self.cx_bits)
            .field("in_open", &self.in_open)
            .finish_non_exhaustive()
    }
}

impl<'lua> LuaHost<'lua> {
    /// Runs `body` inside a fresh [`LuaHost`] frame for a Pack's native
    /// prelude opener (`RV_PACK_OPEN`), passing the frame and a handle for
    /// `env`.
    ///
    /// Inside this frame, [`LuaHost::return_values`] is refused with
    /// [`LuaStatus::ErrMisuse`] because an opener populates `env` instead of
    /// returning Lua values. The caller is responsible for creating `env` and
    /// reading back its entries after `run_open` returns `Ok(())`; handle
    /// arena setup and teardown happen automatically.
    ///
    /// Unlike callbacks created with [`LuaHost::new_function`], `run_open`
    /// does not catch Rust panics thrown by `body`.
    ///
    /// # Errors
    /// Frame initialization failures return [`ErrorCode::LuaRuntime`] rather
    /// than [`ErrorCode::LuaQuota`] or [`ErrorCode::Canceled`]. After `body`
    /// runs (even when it returns `Ok(())`), `run_open` consumes the VM's
    /// shared fatal slot via `take_fatal` (rather than calling `check_fatal`),
    /// so cancellation is surfaced only when a frame operation inside `body`
    /// (such as [`LuaHost::check_cancel`]) already observed and recorded it,
    /// or when a fatal error was already sitting in the shared slot. Returned
    /// errors are classified as:
    /// - [`ErrorCode::Canceled`] when execution is canceled.
    /// - [`ErrorCode::LuaQuota`] when the root cause is a Lua memory error.
    /// - [`ErrorCode::LuaRuntime`] otherwise; if `body` returns an empty
    ///   `message` and a non-fatal error is held on the frame, that held
    ///   error's message is used.
    pub fn run_open<F>(lua: &'lua Lua, env: &Table, body: F) -> Result<(), Error>
    where
        F: FnOnce(&mut LuaHost<'lua>, LuaValue) -> Result<(), String>,
    {
        let mut cx = LuaHost::new(lua, true).map_err(error::make_lua_error)?;
        let env_val = cx
            .push_value(Value::Table(env.clone()))
            .map_err(error::make_lua_error)?;
        let result = body(&mut cx, env_val);
        if let Some(fatal) = cx.take_fatal() {
            return Err(classify_mlua_error(lua, &fatal));
        }
        match result {
            Ok(()) => Ok(()),
            Err(message) => {
                if let Some(held) = cx.held_error.take() {
                    if held.status == LuaStatus::ErrFatal
                        && let Some(err) = held.lua_error
                    {
                        return Err(classify_mlua_error(lua, &err));
                    }
                    if message.is_empty() && !held.message.is_empty() {
                        return Err(make_lua_runtime_error(held.message));
                    }
                }
                Err(make_lua_runtime_error(message))
            }
        }
    }

    fn new(lua: &'lua Lua, in_open: bool) -> mlua::Result<Self> {
        let cx_bits = issue_token(&NEXT_TOKEN)?;
        let errors = vm_errors(lua);
        let fatal = errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fatal
            .clone();
        let arena_table = lua.create_table()?;
        let held_error = fatal.map(|err| HeldError {
            status: LuaStatus::ErrFatal,
            message: root_text(&err),
            lua_error: Some(err),
        });
        Ok(LuaHost {
            lua,
            cx_bits,
            in_open,
            arena_table,
            slots: Vec::new(),
            iters: Vec::new(),
            held_error,
            returns: Vec::new(),
            errors,
        })
    }

    /// Returns this frame's opaque `RvCx.bits` token.
    ///
    /// Allocated from a process-wide monotonic counter shared across all VMs,
    /// with the high bit clear so it cannot collide with [`LuaMark`] values.
    /// Because other active VMs advance the same counter, the numeric value
    /// is not deterministic across runs and must not be exposed to Lua code
    /// or recorded in replay output.
    #[must_use]
    pub const fn cx_bits(&self) -> u64 {
        self.cx_bits
    }

    fn take_fatal(&self) -> Option<mlua::Error> {
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fatal
            .take()
            .or_else(|| {
                self.held_error
                    .as_ref()
                    .filter(|e| e.status == LuaStatus::ErrFatal)
                    .and_then(|e| e.lua_error.clone())
            })
    }

    /// Checks whether a sticky fatal error or cancellation is active.
    fn check_fatal(&mut self) -> Result<(), LuaStatus> {
        if self
            .held_error
            .as_ref()
            .is_some_and(|e| e.status == LuaStatus::ErrFatal)
        {
            return Err(LuaStatus::ErrFatal);
        }
        let shared_fatal = self
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fatal
            .clone();
        if let Some(fatal) = shared_fatal {
            self.held_error = Some(HeldError {
                status: LuaStatus::ErrFatal,
                message: root_text(&fatal),
                lua_error: Some(fatal),
            });
            return Err(LuaStatus::ErrFatal);
        }
        if is_canceled(self.lua) {
            let err = mlua::Error::RuntimeError("lua execution canceled".to_owned());
            self.record_fatal(err);
            return Err(LuaStatus::ErrFatal);
        }
        Ok(())
    }

    fn record_fatal(&mut self, err: mlua::Error) -> LuaStatus {
        let message = root_text(&err);
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fatal = Some(err.clone());
        self.held_error = Some(HeldError {
            status: LuaStatus::ErrFatal,
            message,
            lua_error: Some(err),
        });
        LuaStatus::ErrFatal
    }

    /// Records a contract misuse error on this frame and returns
    /// [`LuaStatus::ErrMisuse`], or [`LuaStatus::ErrFatal`] if a sticky fatal
    /// error or cancellation is active.
    ///
    /// Use this for invalid handles, wrong flags, or out-of-contract calls;
    /// use [`LuaHost::raise`] for ordinary Lua author errors. Unlike
    /// [`LuaHost::raise`], `misuse` does not enforce [`MAX_LINE_BYTES`] on
    /// `message`.
    pub fn misuse(&mut self, message: impl Into<String>) -> LuaStatus {
        if self.check_fatal().is_err() {
            return LuaStatus::ErrFatal;
        }
        self.held_error = Some(HeldError {
            status: LuaStatus::ErrMisuse,
            message: message.into(),
            lua_error: None,
        });
        LuaStatus::ErrMisuse
    }

    fn type_error(&mut self, message: impl Into<String>) -> LuaStatus {
        self.held_error = Some(HeldError {
            status: LuaStatus::ErrType,
            message: message.into(),
            lua_error: None,
        });
        LuaStatus::ErrType
    }

    fn lua_error(&mut self, err: mlua::Error) -> LuaStatus {
        if matches!(crate::error::root_cause(&err), mlua::Error::MemoryError(_))
            || is_canceled(self.lua)
        {
            return self.record_fatal(err);
        }
        let message = root_text(&err);
        self.held_error = Some(HeldError {
            status: LuaStatus::ErrLua,
            message,
            lua_error: Some(err),
        });
        LuaStatus::ErrLua
    }

    fn slot_index(&self, token: u64) -> Option<usize> {
        // Appends always increase the token and release removes a suffix.
        self.slots.binary_search_by_key(&token, |s| s.token).ok()
    }

    fn push_value(&mut self, value: Value) -> mlua::Result<LuaValue> {
        let (kind, string_bytes) = match &value {
            Value::Nil => return Ok(LuaValue::nil()),
            Value::Boolean(b) => return Ok(LuaValue::boolean(*b)),
            Value::Integer(i) => return Ok(LuaValue::integer(*i)),
            Value::Number(n) => return Ok(LuaValue::number(*n)),
            Value::LightUserData(ud) if ud.0.is_null() => return Ok(LuaValue::null()),
            Value::LightUserData(ud) => {
                return Ok(LuaValue {
                    kind: LuaKind::LightUserData.raw(),
                    reserved: 0,
                    payload: ud.0.expose_provenance() as u64,
                });
            }
            Value::String(s) => (
                LuaKind::String,
                Some(s.as_bytes().to_vec().into_boxed_slice()),
            ),
            Value::Table(_) => (LuaKind::Table, None),
            Value::Function(_) => (LuaKind::Function, None),
            Value::UserData(_) => (LuaKind::UserData, None),
            Value::Thread(_) | Value::Error(_) | Value::Other(_) => (LuaKind::Opaque, None),
        };
        self.push_handle(value, kind, string_bytes)
    }

    fn push_handle(
        &mut self,
        value: Value,
        kind: LuaKind,
        string_bytes: Option<Box<[u8]>>,
    ) -> mlua::Result<LuaValue> {
        let token = issue_token(&NEXT_TOKEN)?;
        let slot_index = self.slots.len() + 1;
        self.arena_table.raw_set(slot_index, value)?;
        self.slots.push(ArenaSlot {
            token,
            kind,
            string_bytes,
        });
        Ok(LuaValue {
            kind: kind.raw(),
            reserved: 0,
            payload: token,
        })
    }

    fn resolve_value(&mut self, v: LuaValue) -> Result<Value, LuaStatus> {
        if v.reserved != 0 {
            return Err(self.misuse("value reserved field is not zero"));
        }
        let Some(kind) = LuaKind::from_raw(v.kind) else {
            return Err(self.misuse("value kind is not one of the RV_ constants"));
        };
        match kind {
            LuaKind::Nil => {
                if v.payload != 0 {
                    return Err(self.misuse("nil value payload is not zero"));
                }
                Ok(Value::Nil)
            }
            LuaKind::Null => {
                if v.payload != 0 {
                    return Err(self.misuse("null value payload is not zero"));
                }
                Ok(self.lua.null())
            }
            LuaKind::Boolean => match v.payload {
                0 => Ok(Value::Boolean(false)),
                1 => Ok(Value::Boolean(true)),
                _ => Err(self.misuse("boolean value payload is neither 0 nor 1")),
            },
            LuaKind::Integer =>
            {
                #[expect(clippy::cast_possible_wrap, reason = "i64 bit pattern in u64")]
                Ok(Value::Integer(v.payload as i64))
            }
            LuaKind::Number => Ok(Value::Number(f64::from_bits(v.payload))),
            LuaKind::LightUserData => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "pointer fits in usize on target platforms"
                )]
                let ptr: *mut c_void = std::ptr::with_exposed_provenance_mut(v.payload as usize);
                if ptr.is_null() {
                    return Ok(self.lua.null());
                }
                Ok(Value::LightUserData(LightUserData(ptr)))
            }
            handle_kind => {
                let Some(index) = self.slot_index(v.payload) else {
                    return Err(self.misuse("invalid or released handle"));
                };
                if self.slots[index].kind != handle_kind {
                    return Err(self.misuse("invalid or released handle"));
                }
                self.arena_table
                    .raw_get::<Value>(index + 1)
                    .map_err(|err| self.lua_error(err))
            }
        }
    }

    /// Holds an author-visible Lua error with `message` on this frame and
    /// returns [`LuaStatus::ErrLua`].
    ///
    /// Use this for catchable runtime errors raised from Pack code; use
    /// [`LuaHost::misuse`] for contract violations. Returns
    /// [`LuaStatus::ErrFatal`] if a sticky fatal error or cancellation is
    /// already active (leaving the fatal error in place), or records and
    /// returns [`LuaStatus::ErrMisuse`] when `message.len()` exceeds
    /// [`MAX_LINE_BYTES`].
    pub fn raise(&mut self, message: &str) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        if message.len() > MAX_LINE_BYTES {
            return self.misuse("the error message is longer than 1024 bytes");
        }
        let err = author_refusal(message.to_owned());
        self.held_error = Some(HeldError {
            status: LuaStatus::ErrLua,
            message: message.to_owned(),
            lua_error: Some(err),
        });
        LuaStatus::ErrLua
    }

    /// Borrows the held error's message on this frame, or returns `""` when no
    /// error is held.
    ///
    /// Works for both fatal and non-fatal held errors without checking
    /// cancellation or replacing the held error. The returned slice borrows
    /// `self` mutably until dropped and reflects the held message as of this
    /// call (which later mutating calls such as [`LuaHost::clear_error`] may
    /// clear or replace).
    ///
    /// # Errors
    /// Returns [`LuaStatus`] on failure to match [`PreludeOps`]; the current
    /// implementation always returns `Ok`.
    pub fn error_message(&mut self) -> Result<&str, LuaStatus> {
        if let Some(held) = &self.held_error {
            Ok(held.message.as_str())
        } else {
            Ok("")
        }
    }

    /// Clears a held non-fatal error on this frame and returns
    /// [`LuaStatus::Ok`].
    ///
    /// If a sticky fatal error or cancellation is active on the VM, leaves it
    /// in place and returns [`LuaStatus::ErrFatal`].
    pub fn clear_error(&mut self) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        self.held_error = None;
        LuaStatus::Ok
    }

    /// Reports whether execution has been canceled or a sticky fatal error
    /// (such as memory quota exhaustion) is active on the VM.
    ///
    /// Returns [`LuaStatus::Ok`] when the frame may continue, or
    /// [`LuaStatus::ErrFatal`] otherwise. If cancellation is observed for the
    /// first time, it is recorded as sticky on both this frame and the VM's
    /// shared error slot.
    pub fn check_cancel(&mut self) -> LuaStatus {
        match self.check_fatal() {
            Ok(()) => LuaStatus::Ok,
            Err(s) => s,
        }
    }

    /// Records the current top of this frame's handle arena so later handles
    /// can be released together with [`LuaHost::release_to`].
    ///
    /// When the arena is empty, the mark encodes this frame's
    /// [`LuaHost::cx_bits`] token. Marks are tagged with the high bit so they
    /// cannot be passed back as value handles or iterator tokens, and are
    /// only valid for this frame while the marked slot remains live.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] if a sticky fatal error or cancellation
    /// is active.
    pub fn mark(&mut self) -> Result<LuaMark, LuaStatus> {
        self.check_fatal()?;
        let top = self.slots.last().map_or(self.cx_bits, |s| s.token);
        Ok(LuaMark(MARK_TAG | top))
    }

    /// Releases every handle created in this frame after `mark`, leaving
    /// handles at or before `mark` intact.
    ///
    /// Released slots are cleared to `nil` in the backing Lua arena table so
    /// Lua's garbage collector can reclaim the values, and their tokens are
    /// never reused. Iterators created with [`LuaHost::iter_begin`] live for
    /// the whole frame and are not invalidated by `release_to`. Any scalar
    /// [`LuaValue`] stays valid regardless of arena releases.
    ///
    /// Returns [`LuaStatus::ErrMisuse`] if `mark` lacks the mark tag, belongs
    /// to another frame, or refers to a slot that was already released.
    /// Returns [`LuaStatus::ErrFatal`] if a sticky fatal error or cancellation
    /// is active. If clearing a popped slot in the arena table via `raw_set`
    /// fails, the failure goes through `lua_error` (yielding
    /// [`LuaStatus::ErrLua`], or [`LuaStatus::ErrFatal`] on memory quota
    /// failure or cancellation); the popped slot is no longer usable while its
    /// Lua value stays pinned in the arena table until overwritten or frame
    /// drop, and earlier slots down to `mark` remain live.
    pub fn release_to(&mut self, mark: LuaMark) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        let Some(top) = mark.0.checked_sub(MARK_TAG) else {
            return self.misuse("invalid arena mark");
        };
        let target_len = if top == self.cx_bits {
            0
        } else if let Some(index) = self.slot_index(top) {
            index + 1
        } else {
            return self.misuse("invalid arena mark");
        };
        while self.slots.len() > target_len {
            let slot_index = self.slots.len();
            self.slots.pop();
            if let Err(err) = self.arena_table.raw_set(slot_index, Value::Nil) {
                return self.lua_error(err);
            }
        }
        LuaStatus::Ok
    }

    /// Copies arbitrary raw `bytes` (not required to be UTF-8) into a new Lua
    /// string and returns a [`LuaKind::String`] handle for it.
    ///
    /// Also caches a copy of `bytes` in the handle's arena slot so
    /// [`LuaHost::string_bytes`] can borrow them directly without querying
    /// Lua again. The handle stays live until released with
    /// [`LuaHost::release_to`] or the end of the frame.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or Lua memory quota failure, or [`LuaStatus::ErrLua`] if Lua string
    /// creation or arena insertion fails.
    pub fn new_string(&mut self, bytes: &[u8]) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        let s = self
            .lua
            .create_string(bytes)
            .map_err(|err| self.lua_error(err))?;
        self.push_value(Value::String(s))
            .map_err(|err| self.lua_error(err))
    }

    fn new_owned_string(&mut self, bytes: Vec<u8>) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        // Reuse the serialized bytes for the slot. Shed any spare capacity
        // before Lua allocates its own copy.
        let bytes = bytes.into_boxed_slice();
        let s = self
            .lua
            .create_string(&bytes)
            .map_err(|err| self.lua_error(err))?;
        self.push_handle(Value::String(s), LuaKind::String, Some(bytes))
            .map_err(|err| self.lua_error(err))
    }

    /// Borrows the cached bytes of a [`LuaKind::String`] handle without
    /// allocating or calling back into Lua.
    ///
    /// The returned slice remains valid until the handle is released with
    /// [`LuaHost::release_to`] or the end of the frame.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] if a sticky fatal error or cancellation
    /// is active, [`LuaStatus::ErrType`] if `value` is a valid non-string
    /// value, or [`LuaStatus::ErrMisuse`] if `value` is malformed, released,
    /// or belongs to another frame.
    pub fn string_bytes(&mut self, value: LuaValue) -> Result<&[u8], LuaStatus> {
        self.check_fatal()?;
        if value.kind != LuaKind::String.raw() || value.reserved != 0 {
            let resolved = self.resolve_value(value)?;
            return Err(self.type_error(format!("expected string, got {}", resolved.type_name())));
        }
        let Some(index) = self.slot_index(value.payload) else {
            return Err(self.misuse("invalid or released handle"));
        };
        if self.slots[index].kind != LuaKind::String {
            return Err(self.misuse("invalid or released handle"));
        }
        Ok(self.slots[index].string_bytes.as_deref().unwrap_or(&[]))
    }

    /// Creates a new Lua table pre-sized with `list_hint` sequence slots and
    /// `field_hint` hash slots, and returns a [`LuaKind::Table`] handle.
    ///
    /// Set `flags` to `1` (`RV_TABLE_LIST`) to attach the Engine's list
    /// metatable so the table encodes as a JSON array instead of an object
    /// (the same marker used by `json.array`). Pass `0` for a plain table.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `flags` sets any
    /// bit other than bit 0, or [`LuaStatus::ErrLua`] if table creation fails.
    pub fn new_table(
        &mut self,
        list_hint: u32,
        field_hint: u32,
        flags: u32,
    ) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if flags & !1 != 0 {
            return Err(self.misuse("new_table flags set an unknown bit"));
        }
        let table = self
            .lua
            .create_table_with_capacity(list_hint as usize, field_hint as usize)
            .map_err(|err| self.lua_error(err))?;
        if flags & 1 != 0 {
            table
                .set_metatable(Some(self.lua.array_metatable()))
                .map_err(|err| self.lua_error(err))?;
        }
        self.push_value(Value::Table(table))
            .map_err(|err| self.lua_error(err))
    }

    /// Marks an existing table in place with the Engine's list metatable,
    /// matching `json.array(t)`.
    ///
    /// If `table` already carries the list metatable, returns
    /// [`LuaStatus::Ok`] unchanged. If `table` has any other metatable
    /// (including a sealed or read-only Engine view proxy), refuses the change
    /// with [`LuaStatus::ErrLua`] instead of unsealing or replacing it.
    ///
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error or
    /// cancellation, [`LuaStatus::ErrMisuse`] on an invalid handle,
    /// [`LuaStatus::ErrType`] if `table` is not a table, or
    /// [`LuaStatus::ErrLua`] if `t.set_metatable(Some(marker))` fails (or
    /// [`LuaStatus::ErrFatal`] if that failure is quota exhaustion or
    /// cancellation).
    pub fn mark_list(&mut self, table: LuaValue) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        let val = match self.resolve_value(table) {
            Ok(val) => val,
            Err(s) => return s,
        };
        let Value::Table(t) = val else {
            return self.type_error(format!("expected table, got {}", val.type_name()));
        };
        let marker = self.lua.array_metatable();
        match t.metatable() {
            None => {
                if let Err(err) = t.set_metatable(Some(marker)) {
                    return self.lua_error(err);
                }
                LuaStatus::Ok
            }
            Some(mt) if mt == marker => LuaStatus::Ok,
            Some(mt) => match crate::globals::is_plain_metatable_guard(self.lua, &mt) {
                Ok(true) => match t.set_metatable(Some(marker)) {
                    Ok(()) => LuaStatus::Ok,
                    Err(err) => self.lua_error(err),
                },
                Ok(false) => self.raise("the table already has a metatable"),
                Err(err) => self.lua_error(err),
            },
        }
    }

    /// Returns whether `value` is a table marked with the Engine's list
    /// metatable.
    ///
    /// Unlike [`LuaHost::mark_list`], `is_list` reads through table-backed
    /// Engine views to inspect the backing table's metatable. Non-table values
    /// return `Ok(false)` rather than [`LuaStatus::ErrType`].
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error or
    /// cancellation, [`LuaStatus::ErrMisuse`] if `value` is an invalid or
    /// released handle, or [`LuaStatus::ErrLua`] if unwrapping an Engine view
    /// fails.
    pub fn is_list(&mut self, value: LuaValue) -> Result<bool, LuaStatus> {
        self.check_fatal()?;
        let val = self.resolve_value(value)?;
        let Value::Table(t) = val else {
            return Ok(false);
        };
        let data = view_data(self.lua, &t).map_err(|err| self.lua_error(err))?;
        Ok(data
            .metatable()
            .is_some_and(|mt| mt == self.lua.array_metatable()))
    }

    /// Reads `object[key]`, invoking `__index` if present.
    ///
    /// Prefer [`LuaHost::get_field`] when `key` is a known UTF-8 field name
    /// so no arena slot is consumed for the key string, or
    /// [`LuaHost::raw_get`] when metamethods must be skipped. If `key` is
    /// `nil`, returns `Ok(LuaValue::nil())` without checking `object`'s type.
    /// Non-scalar results are pushed into the frame's handle arena.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if either handle is
    /// invalid, [`LuaStatus::ErrType`] if `object` is neither a table nor a
    /// userdata (when `key` is non-nil), or [`LuaStatus::ErrLua`] if
    /// `__index` raises.
    pub fn get(&mut self, object: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        let obj = self.resolve_value(object)?;
        let k = self.resolve_value(key)?;
        self.get_resolved(obj, k)
    }

    fn get_resolved(&mut self, obj: Value, k: Value) -> Result<LuaValue, LuaStatus> {
        if matches!(k, Value::Nil) {
            return Ok(LuaValue::nil());
        }
        let out = match obj {
            Value::Table(t) => t.get::<Value>(k),
            Value::UserData(ud) => ud.get::<Value>(k),
            other => {
                return Err(self.type_error(format!(
                    "expected table or userdata, got {}",
                    other.type_name()
                )));
            }
        }
        .map_err(|err| self.lua_error(err))?;
        self.push_value(out).map_err(|err| self.lua_error(err))
    }

    /// Reads `object[name]` for a UTF-8 field name, invoking `__index` if
    /// present.
    ///
    /// Choose this over [`LuaHost::get`] for constant or repeated field
    /// lookups: the temporary Lua key string and its bytes are never placed
    /// in the handle arena, so only a non-scalar result uses a slot.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `object` is an
    /// invalid handle, [`LuaStatus::ErrType`] if `object` is neither a table
    /// nor a userdata, or [`LuaStatus::ErrLua`] if key creation fails or
    /// `__index` raises.
    pub fn get_field(&mut self, object: LuaValue, name: &str) -> Result<LuaValue, LuaStatus> {
        let (obj, key) = self.field(object, name)?;
        self.get_resolved(obj, key)
    }

    fn field(&mut self, object: LuaValue, name: &str) -> Result<(Value, Value), LuaStatus> {
        // Only the operation needs the key. No handle escapes to the Pack,
        // so leave both the key and its byte cache out of the arena.
        self.check_fatal()?;
        let key = self
            .lua
            .create_string(name.as_bytes())
            .map_err(|err| self.lua_error(err))?;
        self.check_fatal()?;
        Ok((self.resolve_value(object)?, Value::String(key)))
    }

    /// Reads `table[key]` directly without invoking metamethods.
    ///
    /// For table-backed Engine views, unwraps the view to its backing data
    /// table so reads match [`LuaHost::raw_len`] and [`LuaHost::iter_begin`].
    /// Use [`LuaHost::get`] when reading userdata or when `__index` should
    /// run. Unlike [`LuaHost::get`], `table` must be a table even when `key`
    /// is `nil` (which then returns `Ok(LuaValue::nil())`).
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if either handle is
    /// invalid, [`LuaStatus::ErrType`] if `table` is not a table, or
    /// [`LuaStatus::ErrLua`] if unwrapping an Engine view or reading the
    /// backing table fails.
    pub fn raw_get(&mut self, table: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        let t_val = self.resolve_value(table)?;
        let k = self.resolve_value(key)?;
        let Value::Table(t) = t_val else {
            return Err(self.type_error(format!("expected table, got {}", t_val.type_name())));
        };
        if matches!(k, Value::Nil) {
            return Ok(LuaValue::nil());
        }
        let data = view_data(self.lua, &t).map_err(|err| self.lua_error(err))?;
        let out = data
            .raw_get::<Value>(k)
            .map_err(|err| self.lua_error(err))?;
        self.push_value(out).map_err(|err| self.lua_error(err))
    }

    /// Writes `object[key] = value`, invoking `__newindex` if present.
    ///
    /// Prefer [`LuaHost::set_field`] when `key` is a known UTF-8 field name
    /// so no arena slot is consumed for the key string. Rejects `nil` and
    /// `NaN` keys with [`LuaStatus::ErrLua`] before checking `object`'s type.
    ///
    /// Returns [`LuaStatus::Ok`] on success, [`LuaStatus::ErrFatal`] on a
    /// sticky fatal error, cancellation, or memory quota failure,
    /// [`LuaStatus::ErrMisuse`] if any handle is invalid,
    /// [`LuaStatus::ErrType`] if `object` is neither a table nor a userdata,
    /// or [`LuaStatus::ErrLua`] if the key is `nil` or `NaN` or if `__newindex`
    /// raises (including read-only proxies and userdata without a `newindex`
    /// callback).
    pub fn set(&mut self, object: LuaValue, key: LuaValue, value: LuaValue) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        let obj = match self.resolve_value(object) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let k = match self.resolve_value(key) {
            Ok(v) => v,
            Err(s) => return s,
        };
        self.set_resolved(obj, k, value)
    }

    fn set_resolved(&mut self, obj: Value, k: Value, value: LuaValue) -> LuaStatus {
        let val = match self.resolve_value(value) {
            Ok(v) => v,
            Err(s) => return s,
        };
        if matches!(k, Value::Nil) {
            return self.raise("table index is nil");
        }
        if let Value::Number(n) = k
            && n.is_nan()
        {
            return self.raise("table index is NaN");
        }
        let result = match obj {
            Value::Table(t) => t.set(k, val),
            Value::UserData(ud) => ud.set(k, val),
            other => {
                return self.type_error(format!(
                    "expected table or userdata, got {}",
                    other.type_name()
                ));
            }
        };
        match result {
            Ok(()) => LuaStatus::Ok,
            Err(err) => self.lua_error(err),
        }
    }

    /// Writes `object[name] = value` for a UTF-8 field name, invoking
    /// `__newindex` if present.
    ///
    /// Choose this over [`LuaHost::set`] for constant or repeated field
    /// writes: the temporary Lua key string is kept out of the handle arena.
    ///
    /// Returns [`LuaStatus::Ok`] on success, [`LuaStatus::ErrFatal`] on a
    /// sticky fatal error, cancellation, or memory quota failure,
    /// [`LuaStatus::ErrMisuse`] if `object` or `value` is an invalid handle,
    /// [`LuaStatus::ErrType`] if `object` is neither a table nor a userdata,
    /// or [`LuaStatus::ErrLua`] if key creation fails or `__newindex` raises.
    pub fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus {
        match self.field(object, name) {
            Ok((obj, key)) => self.set_resolved(obj, key, value),
            Err(s) => s,
        }
    }

    /// Returns the count of consecutive entries from index 1 up to the first
    /// `nil`, ignoring `__len` and saturating to `i64::MAX` on overflow.
    ///
    /// Unwraps table-backed Engine views to their backing data table so the
    /// length matches [`LuaHost::raw_get`] and [`LuaHost::iter_begin`].
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error or
    /// cancellation, [`LuaStatus::ErrMisuse`] if `table` is an invalid
    /// handle, [`LuaStatus::ErrType`] if `table` is not a table, or
    /// [`LuaStatus::ErrLua`] if unwrapping an Engine view or reading the
    /// backing table fails.
    pub fn raw_len(&mut self, table: LuaValue) -> Result<i64, LuaStatus> {
        self.check_fatal()?;
        let val = self.resolve_value(table)?;
        let Value::Table(t) = val else {
            return Err(self.type_error(format!("expected table, got {}", val.type_name())));
        };
        let data = view_data(self.lua, &t).map_err(|err| self.lua_error(err))?;
        let len = order::listed(&data).map_err(|err| self.lua_error(err))?;
        Ok(i64::try_from(len).unwrap_or(i64::MAX))
    }

    /// Sets `metatable` (a table, or `nil` to clear it) on `table`.
    ///
    /// Honors sandbox protections automatically: refuses to alter the VM's
    /// globals table (`_G`) or any table whose existing metatable defines a
    /// non-nil `__metatable`, and rejects any new metatable whose raw entries
    /// contain a non-nil `__gc`, `__mode`, or `__close`.
    ///
    /// Returns [`LuaStatus::Ok`] on success, [`LuaStatus::ErrFatal`] on a
    /// sticky fatal error or cancellation, [`LuaStatus::ErrMisuse`] if either
    /// handle is invalid, [`LuaStatus::ErrType`] if `table` is not a table or
    /// `metatable` is neither a table nor `nil`, or [`LuaStatus::ErrLua`] if
    /// protection or sandbox checks refuse the change.
    pub fn set_metatable(&mut self, table: LuaValue, metatable: LuaValue) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        let t_val = match self.resolve_value(table) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let mt_val = match self.resolve_value(metatable) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let Value::Table(t) = t_val else {
            return self.type_error(format!("expected table, got {}", t_val.type_name()));
        };
        if t == self.lua.globals() {
            return self.raise("cannot change a protected metatable");
        }
        let mt_opt = match mt_val {
            Value::Nil => None,
            Value::Table(mt) => {
                for forbidden in ["__gc", "__mode", "__close"] {
                    match mt.raw_get::<Value>(forbidden) {
                        Ok(Value::Nil) => {}
                        Ok(_) => {
                            return self.raise(&format!(
                                "setmetatable: {forbidden} is not available in the sandbox"
                            ));
                        }
                        Err(err) => return self.lua_error(err),
                    }
                }
                Some(mt)
            }
            other => {
                return self.type_error(format!(
                    "expected table or nil for metatable, got {}",
                    other.type_name()
                ));
            }
        };
        match crate::globals::change_metatable(self.lua, &t, mt_opt) {
            Ok(None) => LuaStatus::Ok,
            Ok(Some(refusal)) => self.raise(refusal),
            Err(err) => self.lua_error(err),
        }
    }

    /// Compares `a` and `b` for Lua raw equality (`rawequal(a, b)`) without
    /// invoking `__eq`.
    ///
    /// Uses exact IEEE-754 equality for floats (`NaN` is unequal to itself;
    /// `-0.0` equals `0.0`), exact numeric equality across integer and float
    /// values within `i64`'s range, byte equality for strings, and pointer
    /// identity for tables, functions, userdata, threads, and light userdata.
    /// Non-thread opaque values (`Value::Error`, `Value::Other`) compare
    /// unequal to everything, including themselves. Because `json.null` is a
    /// null light userdata, it equals itself and does not equal `nil`.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error or
    /// cancellation, or [`LuaStatus::ErrMisuse`] if either handle is invalid
    /// or released.
    pub fn raw_equal(&mut self, a: LuaValue, b: LuaValue) -> Result<bool, LuaStatus> {
        self.check_fatal()?;
        let va = self.resolve_value(a)?;
        let vb = self.resolve_value(b)?;
        let eq = match (&va, &vb) {
            (Value::Nil, Value::Nil) => true,
            (Value::Boolean(x), Value::Boolean(y)) => x == y,
            (Value::Integer(x), Value::Integer(y)) => x == y,
            (Value::Number(x), Value::Number(y)) => {
                #[expect(
                    clippy::float_cmp,
                    reason = "Lua rawequal uses exact IEEE-754 float equality"
                )]
                let eq = x == y;
                eq
            }
            (Value::Integer(i), Value::Number(f)) | (Value::Number(f), Value::Integer(i)) => {
                order::f64_to_i64(*f) == Some(*i)
            }
            (Value::LightUserData(x), Value::LightUserData(y)) => x.0 == y.0,
            (Value::String(x), Value::String(y)) => x.as_bytes() == y.as_bytes(),
            (Value::Table(x), Value::Table(y)) => x.to_pointer() == y.to_pointer(),
            (Value::Function(x), Value::Function(y)) => x.to_pointer() == y.to_pointer(),
            (Value::UserData(x), Value::UserData(y)) => x.to_pointer() == y.to_pointer(),
            (Value::Thread(x), Value::Thread(y)) => x.to_pointer() == y.to_pointer(),
            _ => false,
        };
        Ok(eq)
    }

    /// Starts a deterministic walk over `table`, capturing its keys once in
    /// the Engine's `pairs` order.
    ///
    /// Sequential integer keys from 1 through the table's list prefix come
    /// first in ascending order, followed by the remaining non-nil keys sorted
    /// by deterministic key order. For table-backed Engine views, walks the
    /// backing data table; for unreadable function-backed Engine views (such
    /// as `sys`, `tools.packs`, and `tools.stats`), returns an already
    /// finished iterator without error.
    ///
    /// The returned [`LuaIter`] belongs to this frame and stays valid until
    /// the frame ends - [`LuaHost::release_to`] does not invalidate it.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `table` is an
    /// invalid handle, [`LuaStatus::ErrType`] if `table` is not a table, or
    /// [`LuaStatus::ErrLua`] if any non-nil key has no deterministic order
    /// across runs or if inspecting the table fails.
    pub fn iter_begin(&mut self, table: LuaValue) -> Result<LuaIter, LuaStatus> {
        self.check_fatal()?;
        let val = self.resolve_value(table)?;
        let Value::Table(t) = val else {
            return Err(self.type_error(format!("expected table, got {}", val.type_name())));
        };
        let data = match unseal(self.lua, &t).map_err(|err| self.lua_error(err))? {
            Unsealed::Data(data) => data,
            Unsealed::Unreadable(_) => {
                self.lua.create_table().map_err(|err| self.lua_error(err))?
            }
        };
        let listed = order::listed(&data).map_err(|err| self.lua_error(err))?;
        let keys = self
            .lua
            .create_table_with_capacity(listed, 0)
            .map_err(|err| self.lua_error(err))?;
        for index in 1..=listed {
            let k = i64::try_from(index).unwrap_or(i64::MAX);
            keys.raw_set(index, Value::Integer(k))
                .map_err(|err| self.lua_error(err))?;
        }
        let mut places = Vec::new();
        let mut unplaced = FirstRefusal::default();
        for pair in data.pairs::<Value, Value>() {
            let (k, v) = pair.map_err(|err| self.lua_error(err))?;
            let in_list = matches!(&k, Value::Integer(idx)
                if usize::try_from(*idx).is_ok_and(|idx| (1..=listed).contains(&idx)));
            if v.is_nil() || in_list {
                continue;
            }
            match WalkPlace::of(&k) {
                Ok(place) => {
                    places.push(place);
                    keys.raw_set(listed + places.len(), k)
                        .map_err(|err| self.lua_error(err))?;
                }
                Err(type_name) => unplaced.refuse(k, type_name),
            }
        }
        if let Err(type_name) = unplaced.into_result() {
            return Err(self.raise(&format!(
                "table has a {type_name} key, which has no deterministic order across runs"
            )));
        }
        order::sort_list(&keys, listed, &places, WalkPlace::compare)
            .map_err(|err| self.lua_error(err))?;
        let count = listed + places.len();
        let token = issue_token(&NEXT_TOKEN).map_err(|err| self.lua_error(err))?;
        self.iters.push(ActiveIter {
            token,
            snapshot: (count > 0).then_some(Snapshot {
                data,
                keys,
                count,
                at: 1,
            }),
        });
        Ok(LuaIter(token))
    }

    /// Advances an iterator started by [`LuaHost::iter_begin`], returning the
    /// next live `(key, value)` pair or `Ok(None)` when finished.
    ///
    /// Reads live values from the backing table in the key order captured at
    /// `iter_begin`: updates to existing keys are returned, keys set to `nil`
    /// are skipped, and keys inserted after `iter_begin` are not visited. If
    /// reading an entry fails, the cursor stays at that entry. Once
    /// exhausted, the snapshot tables are dropped immediately, and repeated
    /// calls keep returning `Ok(None)`. Non-scalar keys and values are pushed
    /// into this frame's handle arena.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `iter` is unknown
    /// or belongs to another frame, or [`LuaStatus::ErrLua`] if reading the
    /// table or pushing handles fails.
    pub fn iter_next(&mut self, iter: LuaIter) -> Result<Option<(LuaValue, LuaValue)>, LuaStatus> {
        self.check_fatal()?;
        let Ok(idx) = self.iters.binary_search_by_key(&iter.0, |it| it.token) else {
            return Err(self.misuse("invalid iterator token"));
        };
        let Some((key, val)) = self.iters[idx]
            .next_live()
            .map_err(|err| self.lua_error(err))?
        else {
            return Ok(None);
        };
        let k_handle = self.push_value(key).map_err(|err| self.lua_error(err))?;
        let v_handle = self.push_value(val).map_err(|err| self.lua_error(err))?;
        Ok(Some((k_handle, v_handle)))
    }

    /// Wraps `callback` and `drop_guard` in a Lua function and returns a
    /// [`LuaKind::Function`] handle.
    ///
    /// `name` is validated against [`MAX_LINE_BYTES`] and is not currently
    /// attached to the Lua closure. `drop_guard` is retained by the closure
    /// until Lua collects it (typically at VM teardown).
    ///
    /// Each time Lua invokes the returned function, the Engine automatically
    /// rejects calls with more than [`MAX_VALUES`] arguments, opens a fresh
    /// nested [`LuaHost`] frame (where [`LuaHost::return_values`] is
    /// allowed), catches any Rust panic (leaking the panic payload and
    /// surfacing an internal error), propagates sticky fatal errors to the
    /// VM, and forwards the values set by [`LuaHost::return_values`] when
    /// `callback` returns [`LuaStatus::Ok`]. Non-`Ok` statuses raise the held
    /// error message (or a generic status error when none is held).
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `name.len()`
    /// exceeds [`MAX_LINE_BYTES`], or [`LuaStatus::ErrLua`] if Lua function
    /// creation fails.
    pub fn new_function(
        &mut self,
        name: &str,
        callback: NativeCallback,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if name.len() > MAX_LINE_BYTES {
            return Err(self.misuse("the function name is longer than 1024 bytes"));
        }
        let f = create_native_function(self.lua, callback, Some(drop_guard))
            .map_err(|err| self.lua_error(err))?;
        self.push_value(Value::Function(f))
            .map_err(|err| self.lua_error(err))
    }

    /// Calls `callee` with `args` and returns exactly `nresults` handles.
    ///
    /// Extra return values beyond `nresults` are discarded without entering
    /// the handle arena; missing return values are padded with
    /// [`LuaValue::nil`]. Accepts functions, tables with a non-nil raw
    /// `__call` metafield, and userdata whose metatable `__call` lookup is
    /// non-nil. For `__call`, Lua supplies `callee` as the receiver
    /// automatically, so pass only the explicit arguments in `args`.
    /// Callability is checked before resolving `args`.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `args.len()` or
    /// `nresults` exceeds [`MAX_VALUES`] or if any handle is invalid,
    /// [`LuaStatus::ErrType`] if `callee` is not callable, or
    /// [`LuaStatus::ErrLua`] if the call raises.
    pub fn call(
        &mut self,
        callee: LuaValue,
        args: &[LuaValue],
        nresults: usize,
    ) -> Result<Vec<LuaValue>, LuaStatus> {
        self.check_fatal()?;
        if args.len() > MAX_VALUES || nresults > MAX_VALUES {
            return Err(self.misuse("more than 255 values passed or requested"));
        }
        let target = self.resolve_value(callee)?;
        // Check callability before resolving arguments. Lua supplies the
        // receiver to __call, so the Pack's arguments pass through unchanged.
        let mut arguments = || -> Result<MultiValue, LuaStatus> {
            let mut mv = MultiValue::with_capacity(args.len());
            for &arg in args {
                mv.push_back(self.resolve_value(arg)?);
            }
            Ok(mv)
        };
        let returned = match target {
            Value::Function(f) => f.call::<MultiValue>(arguments()?),
            Value::Table(t)
                if t.metatable()
                    .and_then(|mt| mt.raw_get::<Value>("__call").ok())
                    .is_some_and(|v| !v.is_nil()) =>
            {
                t.call::<MultiValue>(arguments()?)
            }
            Value::UserData(ud)
                if ud
                    .metatable()
                    .and_then(|mt| mt.get::<Value>("__call"))
                    .is_ok_and(|v| !v.is_nil()) =>
            {
                ud.call::<MultiValue>(arguments()?)
            }
            other => {
                return Err(self.type_error(format!(
                    "expected function or callable value, got {}",
                    other.type_name()
                )));
            }
        }
        .map_err(|err| self.lua_error(err))?;

        let mut out = Vec::with_capacity(nresults);
        let mut iter = returned.into_iter();
        for _ in 0..nresults {
            let v = iter.next().unwrap_or(Value::Nil);
            out.push(self.push_value(v).map_err(|err| self.lua_error(err))?);
        }
        Ok(out)
    }

    /// Sets the Lua return values for the current native function callback.
    ///
    /// Replaces any values stored by an earlier `return_values` call on this
    /// frame only after every handle in `values` resolves successfully, so a
    /// failed call leaves the previous pending returns unchanged. The stored
    /// values are returned to Lua only if the callback exits with
    /// [`LuaStatus::Ok`].
    ///
    /// Refused with [`LuaStatus::ErrMisuse`] inside [`LuaHost::run_open`],
    /// when `values.len()` exceeds [`MAX_VALUES`], or when any handle in
    /// `values` is invalid or released. Returns [`LuaStatus::ErrFatal`] if a
    /// sticky fatal error or cancellation is active.
    pub fn return_values(&mut self, values: &[LuaValue]) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        if self.in_open {
            return self.misuse("return_values cannot be called inside RV_PACK_OPEN");
        }
        if values.len() > MAX_VALUES {
            return self.misuse("more than 255 return values");
        }
        let mut resolved = Vec::with_capacity(values.len());
        for &v in values {
            match self.resolve_value(v) {
                Ok(val) => resolved.push(val),
                Err(s) => return s,
            }
        }
        self.returns = resolved;
        LuaStatus::Ok
    }

    /// Creates a userdata instance described by `spec`, carrying the raw
    /// pointer `data` and retaining `drop_guard` until Lua collects the
    /// object.
    ///
    /// When `spec.user_values` is greater than 0, allocates a backing Lua
    /// table for GC-traced user-value slots `0..spec.user_values` (initially
    /// `nil`). The Engine wires Lua metamethods automatically from `spec`:
    /// - `__index` checks `spec.methods` first (verifying the receiver's
    ///   `type_id`) and falls back to `spec.index`.
    /// - `__newindex` raises a read-only error when `spec.newindex` is `None`.
    /// - `__tostring` returns `spec.name` when `spec.tostring` is `None`.
    /// - `__len` and `__call` raise errors when their callbacks are `None`.
    /// - `__eq` returns `false` across types and falls back to pointer
    ///   equality when `spec.eq` is `None`.
    /// - `__lt` and `__le` raise errors across types or when absent.
    /// - `getmetatable(u)` returns `spec.name` as a protected string.
    ///
    /// The caller must keep `data` valid (or use `drop_guard` to own and free
    /// it) until Lua garbage-collects the userdata, typically at VM teardown.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if
    /// `spec.user_values` exceeds [`MAX_USER_VALUES`] or `spec.name` is empty
    /// or longer than [`MAX_NAME_BYTES`], or [`LuaStatus::ErrLua`] if Lua
    /// allocation fails.
    pub fn new_userdata(
        &mut self,
        spec: Arc<UserdataSpec>,
        data: *mut c_void,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if spec.user_values > MAX_USER_VALUES {
            return Err(self.misuse("user_values exceeds RV_MAX_USER_VALUES"));
        }
        if spec.name.is_empty() || spec.name.len() > MAX_NAME_BYTES {
            return Err(self.misuse("userdata type name must be 1 to 64 bytes"));
        }
        let user_values = spec.user_values;
        let ud = self
            .lua
            .create_userdata(PackUserdata {
                spec,
                data: data.expose_provenance(),
                _drop_guard: drop_guard,
            })
            .map_err(|err| self.lua_error(err))?;
        if user_values > 0 {
            let uv_table = self
                .lua
                .create_table_with_capacity(user_values as usize, 0)
                .map_err(|err| self.lua_error(err))?;
            ud.set_user_value(uv_table)
                .map_err(|err| self.lua_error(err))?;
        }
        self.push_value(Value::UserData(ud))
            .map_err(|err| self.lua_error(err))
    }

    /// Returns the raw `data` pointer stored in a userdata instance whose
    /// `spec.id` equals `type_id`.
    ///
    /// The pointer is restored with exposed provenance and remains valid only
    /// while the userdata's `drop_guard` has not run. Callers must not
    /// dereference it after the userdata is collected or the VM is dropped.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error or
    /// cancellation, [`LuaStatus::ErrMisuse`] if `value` is an invalid or
    /// released handle, or [`LuaStatus::ErrType`] if `value` is not a native
    /// Pack userdata or belongs to a different `type_id`.
    pub fn userdata_data(
        &mut self,
        value: LuaValue,
        type_id: usize,
    ) -> Result<*mut c_void, LuaStatus> {
        self.check_fatal()?;
        let val = self.resolve_value(value)?;
        let Value::UserData(ud) = val else {
            return Err(self.type_error(format!("expected userdata, got {}", val.type_name())));
        };
        let Ok(borrowed) = ud.borrow::<PackUserdata>() else {
            return Err(self.type_error("userdata belongs to another type"));
        };
        if borrowed.spec.id != type_id {
            return Err(self.type_error("userdata belongs to another type"));
        }
        Ok(std::ptr::with_exposed_provenance_mut(borrowed.data))
    }

    /// Reads 0-based GC-traced user-value slot `index` (`0..user_values`)
    /// from a userdata instance matching both `type_id` and `user_values`.
    ///
    /// Checks slot bounds before resolving `value`. Non-scalar results are
    /// pushed into this frame's handle arena.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `index >=
    /// user_values`, `user_values > MAX_USER_VALUES`, or `value` is an
    /// invalid handle, [`LuaStatus::ErrType`] if `value` is not a native Pack
    /// userdata matching `type_id` and `user_values`, or [`LuaStatus::ErrLua`]
    /// if reading the backing user-value table fails.
    pub fn get_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
    ) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if index >= user_values || user_values > MAX_USER_VALUES {
            return Err(self.misuse("user value index out of bounds"));
        }
        let val = self.resolve_value(value)?;
        let Value::UserData(ud) = val else {
            return Err(self.type_error(format!("expected userdata, got {}", val.type_name())));
        };
        let Ok(borrowed) = ud.borrow::<PackUserdata>() else {
            return Err(self.type_error("userdata belongs to another type"));
        };
        if borrowed.spec.id != type_id || borrowed.spec.user_values != user_values {
            return Err(self.type_error("userdata belongs to another type"));
        }
        drop(borrowed);
        let uv_table: Table = ud.user_value().map_err(|err| self.lua_error(err))?;
        let item = uv_table
            .raw_get::<Value>((index as usize) + 1)
            .map_err(|err| self.lua_error(err))?;
        self.push_value(item).map_err(|err| self.lua_error(err))
    }

    /// Writes `item` into 0-based GC-traced user-value slot `index`
    /// (`0..user_values`) on a userdata instance matching both `type_id` and
    /// `user_values`.
    ///
    /// Checks slot bounds before resolving `value` and `item`. Stored values
    /// are traced by Lua's garbage collector for as long as the userdata
    /// lives.
    ///
    /// Returns [`LuaStatus::Ok`] on success, [`LuaStatus::ErrFatal`] on a
    /// sticky fatal error or cancellation, [`LuaStatus::ErrMisuse`] if
    /// `index >= user_values`, `user_values > MAX_USER_VALUES`, or either
    /// handle is invalid, [`LuaStatus::ErrType`] if `value` is not a native
    /// Pack userdata matching `type_id` and `user_values`, or
    /// [`LuaStatus::ErrLua`] if writing the backing user-value table fails.
    pub fn set_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
        item: LuaValue,
    ) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        if index >= user_values || user_values > MAX_USER_VALUES {
            return self.misuse("user value index out of bounds");
        }
        let val = match self.resolve_value(value) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let item_val = match self.resolve_value(item) {
            Ok(v) => v,
            Err(s) => return s,
        };
        let Value::UserData(ud) = val else {
            return self.type_error(format!("expected userdata, got {}", val.type_name()));
        };
        let is_match = ud
            .borrow::<PackUserdata>()
            .is_ok_and(|b| b.spec.id == type_id && b.spec.user_values == user_values);
        if !is_match {
            return self.type_error("userdata belongs to another type");
        }
        let uv_table: Table = match ud.user_value() {
            Ok(t) => t,
            Err(err) => return self.lua_error(err),
        };
        match uv_table.raw_set((index as usize) + 1, item_val) {
            Ok(()) => LuaStatus::Ok,
            Err(err) => self.lua_error(err),
        }
    }

    /// Parses a single JSON document in `json` using `json.decode`'s rules,
    /// prefixing raised error messages with `who`.
    ///
    /// Inputs larger than 8 MiB (8,388,608 bytes) are refused. Non-scalar
    /// decoded values (strings, arrays, and objects) are pushed into this
    /// frame's handle arena; JSON `null` returns a [`LuaKind::Null`] value.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `who` is empty or
    /// longer than [`MAX_LINE_BYTES`], or [`LuaStatus::ErrLua`] if `json`
    /// exceeds the 8 MiB limit, fails to parse, or cannot be converted to a
    /// Lua value.
    pub fn from_json(&mut self, who: &str, json: &str) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if who.is_empty() || who.len() > MAX_LINE_BYTES {
            return Err(self.misuse("who must be 1 to 1024 bytes"));
        }
        if json.len() > JSON_INPUT_LIMIT {
            return Err(self.raise(&format!(
                "{who}: input exceeds the {JSON_INPUT_LIMIT}-byte limit"
            )));
        }
        let document = match json_of_text(json.as_bytes()) {
            Ok(doc) => doc,
            Err(err) => return Err(self.raise(&format!("{who}: {err}"))),
        };
        let lua_val = self
            .lua
            .to_value(&document)
            .map_err(|err| self.lua_error(err))?;
        self.push_value(lua_val).map_err(|err| self.lua_error(err))
    }

    /// Encodes `value` as compact UTF-8 JSON bytes using `json.encode`'s
    /// strict (non-debug) rules, prefixing raised error messages with `who`.
    ///
    /// Reads through table-backed Engine views automatically and reuses the
    /// serialized byte buffer directly inside the returned [`LuaKind::String`]
    /// arena slot so [`LuaHost::string_bytes`] can borrow it without an extra
    /// copy.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] on a sticky fatal error, cancellation,
    /// or memory quota failure, [`LuaStatus::ErrMisuse`] if `who` is empty or
    /// longer than [`MAX_LINE_BYTES`] or if `value` is an invalid handle, or
    /// [`LuaStatus::ErrLua`] if `value` violates `json.encode` rules or
    /// serialization fails.
    pub fn to_json(&mut self, who: &str, value: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if who.is_empty() || who.len() > MAX_LINE_BYTES {
            return Err(self.misuse("who must be 1 to 1024 bytes"));
        }
        let val = self.resolve_value(value)?;
        let json = to_json(self.lua, who, false, &val).map_err(|err| self.lua_error(err))?;
        let bytes = serde_json::to_vec(&json)
            .map_err(|err| self.lua_error(author_refusal(format!("{who}: {err}"))))?;
        drop(json);
        self.new_owned_string(bytes)
    }
}

impl PreludeOps for LuaHost<'_> {
    fn cx_bits(&self) -> u64 {
        LuaHost::cx_bits(self)
    }

    fn misuse(&mut self, message: &str) -> LuaStatus {
        LuaHost::misuse(self, message)
    }

    fn raise(&mut self, message: &str) -> LuaStatus {
        LuaHost::raise(self, message)
    }

    fn error_message(&mut self) -> Result<&str, LuaStatus> {
        LuaHost::error_message(self)
    }

    fn clear_error(&mut self) -> LuaStatus {
        LuaHost::clear_error(self)
    }

    fn check_cancel(&mut self) -> LuaStatus {
        LuaHost::check_cancel(self)
    }

    fn mark(&mut self) -> Result<LuaMark, LuaStatus> {
        LuaHost::mark(self)
    }

    fn release_to(&mut self, mark: LuaMark) -> LuaStatus {
        LuaHost::release_to(self, mark)
    }

    fn new_string(&mut self, bytes: &[u8]) -> Result<LuaValue, LuaStatus> {
        LuaHost::new_string(self, bytes)
    }

    fn string_bytes(&mut self, value: LuaValue) -> Result<&[u8], LuaStatus> {
        LuaHost::string_bytes(self, value)
    }

    fn new_table(
        &mut self,
        list_hint: u32,
        field_hint: u32,
        flags: u32,
    ) -> Result<LuaValue, LuaStatus> {
        LuaHost::new_table(self, list_hint, field_hint, flags)
    }

    fn mark_list(&mut self, table: LuaValue) -> LuaStatus {
        LuaHost::mark_list(self, table)
    }

    fn is_list(&mut self, value: LuaValue) -> Result<bool, LuaStatus> {
        LuaHost::is_list(self, value)
    }

    fn get(&mut self, object: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus> {
        LuaHost::get(self, object, key)
    }

    fn get_field(&mut self, object: LuaValue, name: &str) -> Result<LuaValue, LuaStatus> {
        LuaHost::get_field(self, object, name)
    }

    fn raw_get(&mut self, table: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus> {
        LuaHost::raw_get(self, table, key)
    }

    fn set(&mut self, object: LuaValue, key: LuaValue, value: LuaValue) -> LuaStatus {
        LuaHost::set(self, object, key, value)
    }

    fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus {
        LuaHost::set_field(self, object, name, value)
    }

    fn raw_len(&mut self, table: LuaValue) -> Result<i64, LuaStatus> {
        LuaHost::raw_len(self, table)
    }

    fn set_metatable(&mut self, table: LuaValue, metatable: LuaValue) -> LuaStatus {
        LuaHost::set_metatable(self, table, metatable)
    }

    fn raw_equal(&mut self, a: LuaValue, b: LuaValue) -> Result<bool, LuaStatus> {
        LuaHost::raw_equal(self, a, b)
    }

    fn iter_begin(&mut self, table: LuaValue) -> Result<LuaIter, LuaStatus> {
        LuaHost::iter_begin(self, table)
    }

    fn iter_next(&mut self, iter: LuaIter) -> Result<Option<(LuaValue, LuaValue)>, LuaStatus> {
        LuaHost::iter_next(self, iter)
    }

    fn new_function(
        &mut self,
        name: &str,
        callback: NativeCallback,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        LuaHost::new_function(self, name, callback, drop_guard)
    }

    fn call(
        &mut self,
        callee: LuaValue,
        args: &[LuaValue],
        nresults: usize,
    ) -> Result<Vec<LuaValue>, LuaStatus> {
        LuaHost::call(self, callee, args, nresults)
    }

    fn return_values(&mut self, values: &[LuaValue]) -> LuaStatus {
        LuaHost::return_values(self, values)
    }

    fn new_userdata(
        &mut self,
        spec: Arc<UserdataSpec>,
        data: *mut c_void,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        LuaHost::new_userdata(self, spec, data, drop_guard)
    }

    fn userdata_data(&mut self, value: LuaValue, type_id: usize) -> Result<*mut c_void, LuaStatus> {
        LuaHost::userdata_data(self, value, type_id)
    }

    fn get_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
    ) -> Result<LuaValue, LuaStatus> {
        LuaHost::get_user_value(self, value, type_id, user_values, index)
    }

    fn set_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
        item: LuaValue,
    ) -> LuaStatus {
        LuaHost::set_user_value(self, value, type_id, user_values, index, item)
    }

    fn from_json(&mut self, who: &str, json: &str) -> Result<LuaValue, LuaStatus> {
        LuaHost::from_json(self, who, json)
    }

    fn to_json(&mut self, who: &str, value: LuaValue) -> Result<LuaValue, LuaStatus> {
        LuaHost::to_json(self, who, value)
    }
}

fn vm_errors(lua: &Lua) -> Arc<Mutex<VmErrors>> {
    if let Some(existing) = lua.app_data_ref::<Arc<Mutex<VmErrors>>>() {
        return Arc::clone(&existing);
    }
    let errors = Arc::new(Mutex::new(VmErrors::default()));
    lua.set_app_data(Arc::clone(&errors));
    errors
}

fn is_canceled(lua: &Lua) -> bool {
    lua.app_data_ref::<CancelHook>()
        .is_some_and(|hook| hook.is_canceled())
}

fn classify_mlua_error(lua: &Lua, err: &mlua::Error) -> Error {
    if is_canceled(lua) {
        return Error::new(
            ErrorCode::Canceled,
            "lua execution canceled",
            ErrorCode::Canceled.prose(),
        );
    }
    if matches!(crate::error::root_cause(err), mlua::Error::MemoryError(_)) {
        return Error::new(
            ErrorCode::LuaQuota,
            "lua memory limit exceeded",
            ErrorCode::LuaQuota.prose(),
        );
    }
    make_lua_runtime_error(root_text(err))
}

fn create_native_function(
    lua: &Lua,
    callback: NativeCallback,
    drop_guard: Option<Arc<dyn Send + Sync>>,
) -> mlua::Result<Function> {
    lua.create_function(move |lua, args: MultiValue| {
        let _keep_alive = &drop_guard;
        if args.len() > MAX_VALUES {
            return Err(author_refusal("more than 255 arguments passed".to_owned()));
        }
        let mut cx = LuaHost::new(lua, false)?;
        let mut arg_handles = Vec::with_capacity(args.len());
        for arg in args {
            arg_handles.push(cx.push_value(arg)?);
        }
        let status = match panic::catch_unwind(AssertUnwindSafe(|| {
            callback(&mut PreludeFrame::new(&mut cx), &arg_handles)
        })) {
            Ok(status) => status,
            Err(payload) => {
                std::mem::forget(payload);
                return Err(mlua::Error::external(error::make_internal_error(
                    "native prelude callback panicked",
                )));
            }
        };
        if let Some(fatal) = cx.take_fatal() {
            return Err(fatal);
        }
        if status == LuaStatus::Ok {
            return Ok(MultiValue::from_vec(cx.returns));
        }
        if let Some(held) = cx.held_error.take() {
            if let Some(err) = held.lua_error {
                return Err(err);
            }
            if !held.message.is_empty() {
                return Err(author_refusal(held.message));
            }
        }
        Err(author_refusal(format!(
            "native function failed with status {}",
            status.raw()
        )))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use runvil_engine_types::packs::Prelude;
    use runvil_types::PackId;

    use super::{
        LuaHost, LuaIter, LuaKind, LuaMark, LuaStatus, LuaValue, MARK_TAG, PreludeFrame,
        UserdataSpec, issue_token,
    };
    use crate::prelude::install_preludes;
    use crate::test_vm::TestVm;
    use runvil_prelude::native_prelude;

    struct DropCounter(Arc<AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn native_prelude_installs_table_functions_userdata_and_runs_before_lua_prelude() {
        let drops = Arc::new(AtomicUsize::new(0));
        let drops_for_open = Arc::clone(&drops);
        let native = native_prelude(move |cx, env, pack_id| {
            let tbl = cx.new_table(0, 2, 0).map_err(|_| "new_table".to_owned())?;
            let id_str = cx
                .new_string(pack_id.to_string().as_bytes())
                .map_err(|_| "new_string".to_owned())?;
            if cx.set_field(tbl, "id", id_str) != LuaStatus::Ok {
                return Err("set_field id".to_owned());
            }

            // Function that parses JSON and encodes it back
            let echo_fn = cx
                .new_function(
                    "kit.echo",
                    Arc::new(|h, args| {
                        let Some(&first) = args.first() else {
                            return h.raise("kit.echo expects 1 argument");
                        };
                        let Ok(encoded) = h.to_json("kit.echo", first) else {
                            return LuaStatus::ErrLua;
                        };
                        let Ok(bytes) = h.string_bytes(encoded) else {
                            return LuaStatus::ErrLua;
                        };
                        let text = String::from_utf8_lossy(bytes).into_owned();
                        let Ok(decoded) = h.from_json("kit.echo", &text) else {
                            return LuaStatus::ErrLua;
                        };
                        h.return_values(&[decoded])
                    }),
                    Arc::new(()),
                )
                .map_err(|_| "new_function".to_owned())?;
            if cx.set_field(tbl, "echo", echo_fn) != LuaStatus::Ok {
                return Err("set_field echo".to_owned());
            }

            // Callable userdata with method, user value, and drop guard
            let mut methods = HashMap::new();
            methods.insert(
                "tag".to_owned(),
                Arc::new(|h: &mut PreludeFrame<'_>, args: &[LuaValue]| {
                    let uv = match h.get_user_value(args[0], 0x1234, 1, 0) {
                        Ok(uv) => uv,
                        Err(s) => return s,
                    };
                    h.return_values(&[uv])
                }) as super::NativeCallback,
            );
            let spec = Arc::new(UserdataSpec {
                id: 0x1234,
                name: "kit.Box".to_owned(),
                user_values: 1,
                methods,
                index: None,
                newindex: None,
                tostring: None,
                eq: None,
                lt: None,
                le: None,
                len: Some(Arc::new(|h, _args| {
                    h.return_values(&[LuaValue::integer(7)])
                })),
                call: Some(Arc::new(|h, args| {
                    let n = args.get(1).copied().unwrap_or(LuaValue::integer(0));
                    h.return_values(&[n])
                })),
            });
            let ud = cx
                .new_userdata(
                    spec,
                    ptr::without_provenance_mut::<c_void>(99),
                    Arc::new(DropCounter(Arc::clone(&drops_for_open))),
                )
                .map_err(|_| "new_userdata".to_owned())?;
            let label = cx.new_string(b"boxed-uv").map_err(|_| "label".to_owned())?;
            if cx.set_user_value(ud, 0x1234, 1, 0, label) != LuaStatus::Ok {
                return Err("set_user_value".to_owned());
            }
            let tag = cx.get_field(ud, "tag").unwrap();
            let result = cx.call(tag, &[ud], 1).unwrap();
            assert_eq!(cx.string_bytes(result[0]).unwrap(), b"boxed-uv");
            let n = LuaValue::integer(13);
            assert_eq!(cx.call(ud, &[n], 2).unwrap(), [n, LuaValue::nil()]);
            assert_eq!(cx.set_field(ud, "tag", n), LuaStatus::ErrLua);
            assert!(cx.error_message().unwrap().contains("kit.Box is read-only"));
            assert_eq!(cx.clear_error(), LuaStatus::Ok);
            if cx.set_field(tbl, "box", ud) != LuaStatus::Ok {
                return Err("set_field box".to_owned());
            }

            if cx.set_field(env, "kit", tbl) != LuaStatus::Ok {
                return Err("set_field kit".to_owned());
            }
            Ok(())
        });

        let prelude = Prelude::new(
            PackId::parse("kit").expect("valid Pack id"),
            "kit.wrapped = kit.id .. '-lua'",
        )
        .with_native(native);
        let vm = TestVm::new().build();
        install_preludes(vm.lua(), &[prelude]).expect("hybrid prelude installs");
        let out: String = vm.eval(
            "assert(kit.id == 'kit')\n\
             assert(kit.wrapped == 'kit-lua')\n\
             assert(tostring(kit.box) == 'kit.Box')\n\
             assert(getmetatable(kit.box) == 'kit.Box')\n\
             assert(#kit.box == 7)\n\
             assert(kit.box:tag() == 'boxed-uv')\n\
             assert(kit.box(42) == 42)\n\
             local echoed = kit.echo({ a = 1, b = json.array({ 2, 3 }) })\n\
             assert(echoed.a == 1 and echoed.b[2] == 3)\n\
             local ok = pcall(function() kit.extra = 1 end)\n\
             assert(not ok, 'top-level prelude table must be sealed')\n\
             return 'ok'",
        );
        assert_eq!(out, "ok");
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(vm);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "userdata drop runs on VM teardown"
        );
    }

    #[test]
    fn native_access_and_calls_use_the_actual_receiver_and_arguments() {
        struct Item(i64);

        impl mlua::UserData for Item {
            fn add_fields<F: mlua::UserDataFields<Self>>(fields: &mut F) {
                fields.add_field_method_get("value", |_, item| Ok(item.0));
                fields.add_field_method_set("value", |_, item, n| {
                    item.0 = n;
                    Ok(())
                });
            }
        }

        let vm = TestVm::new().build();
        let env: mlua::Table = vm.eval(
            "return { t = setmetatable({x = 7}, {__call = function(self, a, b)
                if a == nil then error('missing first argument') end
                return self.x, a, b
            end}) }",
        );
        env.set("item", Item(0)).unwrap();
        LuaHost::run_open(vm.lua(), &env, |cx, env| {
            let item = cx.get_field(env, "item").unwrap();
            let t = cx.get_field(env, "t").unwrap();
            let a = LuaValue::integer(11);
            let b = LuaValue::integer(13);
            let x = LuaValue::integer(7);
            assert_eq!(cx.set_field(item, "value", a), LuaStatus::Ok);
            assert_eq!(cx.get_field(item, "value"), Ok(a));
            assert_eq!(cx.call(t, &[a, b], 4).unwrap(), [x, a, b, LuaValue::nil()]);
            assert_eq!(cx.call(t, &[a, b], 2).unwrap(), [x, a]);
            assert_eq!(cx.call(t, &[], 0), Err(LuaStatus::ErrLua));
            assert!(
                cx.error_message()
                    .unwrap()
                    .contains("missing first argument")
            );
            assert_eq!(cx.clear_error(), LuaStatus::Ok);

            let invalid = LuaValue { reserved: 1, ..a };
            assert_eq!(cx.call(env, &[invalid], 1), Err(LuaStatus::ErrType));
            assert_eq!(cx.call(t, &[invalid], 1), Err(LuaStatus::ErrMisuse));
            assert_eq!(cx.call(t, &[a], 256), Err(LuaStatus::ErrMisuse));
            assert_eq!(cx.call(t, &[a], 0).unwrap(), []);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn named_access_keeps_only_returned_handles_until_release() {
        let vm = TestVm::new().build();
        let env: mlua::Table = vm.eval("return { label = 'kept' }");
        LuaHost::run_open(vm.lua(), &env, |cx, env| {
            let mark = cx.mark().unwrap();
            let initial = cx.slots.len();
            for i in 0..100 {
                assert_eq!(cx.get_field(env, "missing"), Ok(LuaValue::nil()));
                let score = LuaValue::integer(i);
                assert_eq!(cx.set_field(env, "score", score), LuaStatus::Ok);
                assert_eq!(cx.get_field(env, "score"), Ok(score));
            }
            let invalid = LuaValue { reserved: 1, ..env };
            assert_eq!(cx.get_field(invalid, "bad"), Err(LuaStatus::ErrMisuse));
            assert_eq!(cx.set_field(env, "bad", invalid), LuaStatus::ErrMisuse);
            assert_eq!(cx.clear_error(), LuaStatus::Ok);
            assert_eq!(cx.slots.len(), initial);
            let label = cx.get_field(env, "label").unwrap();
            assert_eq!(cx.slots.len(), initial + 1);
            assert_eq!(cx.string_bytes(label).unwrap(), b"kept");
            assert_eq!(cx.release_to(mark), LuaStatus::Ok);
            assert_eq!(cx.string_bytes(label), Err(LuaStatus::ErrMisuse));
            assert_eq!(cx.slots.len(), initial);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn native_json_reuses_the_output_buffer_until_release() {
        let vm = TestVm::new().build();
        let mut cx = LuaHost::new(vm.lua(), false).unwrap();
        let text = "x\0\nβ\"";
        let input = cx.new_string(text.as_bytes()).unwrap();
        let base = cx.mark().unwrap();
        let bytes = serde_json::to_string(text).unwrap().into_bytes();
        let exact = bytes.clone().into_boxed_slice().into_vec();
        assert_eq!(exact.len(), exact.capacity());
        let ptr = exact.as_ptr();
        let owned = cx.new_owned_string(exact).unwrap();
        assert_eq!(cx.string_bytes(owned).unwrap().as_ptr(), ptr);
        let encoded = cx.to_json("test", input).unwrap();
        assert_eq!(cx.string_bytes(encoded).unwrap(), bytes);
        assert!(cx.raw_equal(owned, encoded).unwrap());
        assert_eq!(cx.release_to(base), LuaStatus::Ok);
        assert_eq!(cx.string_bytes(owned), Err(LuaStatus::ErrMisuse));
        assert_eq!(cx.string_bytes(encoded), Err(LuaStatus::ErrMisuse));
        assert_eq!(cx.string_bytes(input).unwrap(), text.as_bytes());
    }

    #[test]
    fn arena_marks_require_a_live_prefix_and_handles_do_not_alias_after_reuse() {
        let vm = TestVm::new().build();
        let mut cx = LuaHost::new(vm.lua(), false).unwrap();
        let empty = cx.mark().unwrap();
        let table = cx.new_table(0, 0, 0).unwrap();
        let n = LuaValue::integer(1);
        assert_eq!(cx.set(table, n, n), LuaStatus::Ok);
        let walk = cx.iter_begin(table).unwrap();
        let base = cx.mark().unwrap();
        let old = cx.new_string(b"old").unwrap();
        let gone = cx.mark().unwrap();
        assert_eq!(cx.release_to(base), LuaStatus::Ok);
        let live = cx.new_string(b"new").unwrap();
        let tail = cx.new_string(b"tail").unwrap();
        assert_eq!(cx.string_bytes(old), Err(LuaStatus::ErrMisuse));
        assert_eq!(cx.raw_equal(old, live), Err(LuaStatus::ErrMisuse));
        for invalid in [gone, LuaMark(0), LuaMark(walk.0), LuaMark(table.payload)] {
            assert_eq!(cx.release_to(invalid), LuaStatus::ErrMisuse);
        }
        for bits in [base.0, walk.0, table.payload] {
            let wrong = LuaValue {
                payload: bits,
                ..live
            };
            assert_eq!(cx.string_bytes(wrong), Err(LuaStatus::ErrMisuse));
        }
        for bits in [base.0, table.payload, live.payload] {
            assert_eq!(cx.iter_next(LuaIter(bits)), Err(LuaStatus::ErrMisuse));
        }
        assert_eq!(cx.clear_error(), LuaStatus::Ok);
        assert_eq!(cx.string_bytes(live).unwrap(), b"new");
        assert_eq!(cx.string_bytes(tail).unwrap(), b"tail");
        assert_eq!(cx.iter_next(walk).unwrap(), Some((n, n)));
        assert_eq!(cx.release_to(base), LuaStatus::Ok);
        assert_eq!(cx.string_bytes(live), Err(LuaStatus::ErrMisuse));
        assert_eq!(cx.raw_len(table).unwrap(), 1);
        assert_eq!(cx.release_to(empty), LuaStatus::Ok);
        assert_eq!(cx.raw_len(table), Err(LuaStatus::ErrMisuse));
    }

    #[test]
    fn nested_and_later_frames_reject_the_same_positions_from_another_call() {
        let vm = TestVm::new().build();
        let table = vm.lua().create_table().unwrap();
        let mut previous = None;
        LuaHost::run_open(vm.lua(), &table, |outer, env| {
            let mark = outer.mark().unwrap();
            let s = outer.new_string(b"outer").unwrap();
            let walk = outer.iter_begin(env).unwrap();
            previous = Some((mark, s, walk));
            LuaHost::run_open(vm.lua(), &table, |inner, env| {
                assert_ne!(outer.cx_bits(), inner.cx_bits());
                let checkpoint = inner.mark().unwrap();
                let current = inner.new_string(b"inner").unwrap();
                let iter = inner.iter_begin(env).unwrap();
                assert_eq!(inner.release_to(mark), LuaStatus::ErrMisuse);
                assert_eq!(inner.string_bytes(s), Err(LuaStatus::ErrMisuse));
                assert_eq!(inner.iter_next(walk), Err(LuaStatus::ErrMisuse));
                assert_eq!(outer.release_to(checkpoint), LuaStatus::ErrMisuse);
                assert_eq!(outer.string_bytes(current), Err(LuaStatus::ErrMisuse));
                assert_eq!(outer.iter_next(iter), Err(LuaStatus::ErrMisuse));
                assert_eq!(inner.string_bytes(current).unwrap(), b"inner");
                Ok(())
            })
            .unwrap();
            assert_eq!(outer.string_bytes(s).unwrap(), b"outer");
            Ok(())
        })
        .unwrap();
        let (mark, s, walk) = previous.unwrap();
        LuaHost::run_open(vm.lua(), &table, |later, env| {
            let checkpoint = later.mark().unwrap();
            let current = later.new_string(b"later").unwrap();
            let iter = later.iter_begin(env).unwrap();
            assert_eq!(later.release_to(mark), LuaStatus::ErrMisuse);
            assert_eq!(later.string_bytes(s), Err(LuaStatus::ErrMisuse));
            assert_eq!(later.iter_next(walk), Err(LuaStatus::ErrMisuse));
            assert_eq!(later.string_bytes(current).unwrap(), b"later");
            assert_eq!(later.iter_next(iter).unwrap(), None);
            assert_eq!(later.release_to(checkpoint), LuaStatus::Ok);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn tokens_do_not_repeat_in_concurrent_vms_or_wrap_at_exhaustion() {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let lua = mlua::Lua::new();
                    let mut cx = LuaHost::new(&lua, false).unwrap();
                    let t = cx.new_table(0, 0, 0).unwrap();
                    [
                        cx.cx_bits(),
                        t.payload,
                        cx.iter_begin(t).unwrap().0,
                        cx.mark().unwrap().0,
                    ]
                })
            })
            .collect();
        let ids: std::collections::HashSet<_> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        assert_eq!(ids.len(), 16);
        let next = AtomicU64::new(MARK_TAG - 1);
        assert_eq!(issue_token(&next).unwrap(), MARK_TAG - 1);
        assert!(issue_token(&next).is_err());
        assert!(issue_token(&next).is_err());
        assert_eq!(next.load(Ordering::Relaxed), MARK_TAG);
    }

    #[test]
    fn completed_walks_drop_both_tables_and_stay_done() {
        let vm = TestVm::new().build();
        let mut cx = LuaHost::new(vm.lua(), false).unwrap();
        let table = cx.new_table(0, 0, 0).unwrap();
        let one = LuaValue::integer(1);
        let two = LuaValue::integer(2);
        let three = LuaValue::integer(3);
        let empty = cx.iter_begin(table).unwrap();
        assert!(cx.iters[0].snapshot.is_none());
        assert_eq!(cx.set(table, one, one), LuaStatus::Ok);
        let single = cx.iter_begin(table).unwrap();
        assert_eq!(cx.set(table, two, two), LuaStatus::Ok);
        let pair = cx.iter_begin(table).unwrap();
        assert_eq!(cx.set(table, one, three), LuaStatus::Ok);
        assert_eq!(cx.iter_next(single).unwrap(), Some((one, three)));
        assert!(cx.iters[1].snapshot.is_none());
        assert_eq!(cx.iter_next(pair).unwrap(), Some((one, three)));
        assert!(cx.iters[2].snapshot.is_some());
        assert_eq!(cx.set(table, two, LuaValue::nil()), LuaStatus::Ok);
        assert_eq!(cx.iter_next(pair).unwrap(), None);
        assert!(cx.iters[2].snapshot.is_none());
        assert_eq!(cx.set(table, two, two), LuaStatus::Ok);
        for iter in [empty, single, pair] {
            assert_eq!(cx.iter_next(iter).unwrap(), None);
            assert_eq!(cx.iter_next(iter).unwrap(), None);
        }
    }

    #[test]
    fn arena_mark_and_release_to_invalidate_released_handles_and_iteration_is_deterministic() {
        let native = native_prelude(|cx, env, _pack| {
            let mark = cx.mark().map_err(|_| "mark".to_owned())?;
            let temp = cx.new_string(b"temp").map_err(|_| "temp".to_owned())?;
            assert_eq!(cx.release_to(mark), LuaStatus::Ok);
            assert_eq!(cx.string_bytes(temp), Err(LuaStatus::ErrMisuse));
            assert_eq!(cx.clear_error(), LuaStatus::Ok);

            let t = cx.new_table(2, 2, 0).map_err(|_| "t".to_owned())?;
            let s_b = cx.new_string(b"b").map_err(|_| "b".to_owned())?;
            let s_a = cx.new_string(b"a").map_err(|_| "a".to_owned())?;
            assert_eq!(cx.set(t, s_b, LuaValue::integer(2)), LuaStatus::Ok);
            assert_eq!(cx.set(t, s_a, LuaValue::integer(1)), LuaStatus::Ok);
            assert_eq!(
                cx.set(t, LuaValue::integer(1), LuaValue::integer(10)),
                LuaStatus::Ok
            );

            let iter = cx.iter_begin(t).map_err(|_| "iter_begin".to_owned())?;
            let first = cx.iter_next(iter).map_err(|_| "1".to_owned())?.unwrap();
            assert_eq!(first, (LuaValue::integer(1), LuaValue::integer(10)));
            let second = cx.iter_next(iter).map_err(|_| "2".to_owned())?.unwrap();
            assert_eq!(cx.string_bytes(second.0).unwrap(), b"a");
            let third = cx.iter_next(iter).map_err(|_| "3".to_owned())?.unwrap();
            assert_eq!(cx.string_bytes(third.0).unwrap(), b"b");
            assert_eq!(cx.iter_next(iter).map_err(|_| "end".to_owned())?, None);

            assert_eq!(
                cx.set_field(env, "walked", LuaValue::boolean(true)),
                LuaStatus::Ok
            );
            assert_eq!(
                cx.set_field(
                    env,
                    "k",
                    LuaValue {
                        kind: LuaKind::Null.raw(),
                        reserved: 0,
                        payload: 0
                    }
                ),
                LuaStatus::Ok
            );
            Ok(())
        });
        let prelude = Prelude::native(PackId::parse("walk").unwrap(), native);
        let vm = TestVm::new().build();
        install_preludes(vm.lua(), &[prelude]).expect("prelude installs");
        let walked: bool = vm.eval("assert(k == json.null); return walked");
        assert!(walked);
    }

    #[test]
    fn native_prelude_sparse_raw_len_and_attached_metatable_guards_stay_deterministic() {
        crate::test_vm::for_each_vm_seed(16, |vm| {
            let native = native_prelude(|cx, env, _pack| {
                let sparse = cx.new_table(0, 5, 0).map_err(|_| "sparse".to_owned())?;
                for k in [1, 2, 3, 5] {
                    assert_eq!(
                        cx.set(sparse, LuaValue::integer(k), LuaValue::integer(k)),
                        LuaStatus::Ok
                    );
                }
                assert_eq!(
                    cx.set(sparse, LuaValue::boolean(false), LuaValue::boolean(true)),
                    LuaStatus::Ok
                );
                assert_eq!(cx.raw_len(sparse), Ok(3));

                let mt = cx.new_table(0, 0, 0).map_err(|_| "mt".to_owned())?;
                let target = cx.new_table(0, 0, 0).map_err(|_| "target".to_owned())?;
                assert_eq!(cx.set_metatable(target, mt), LuaStatus::Ok);
                let v = cx.new_string(b"v").map_err(|_| "v".to_owned())?;
                assert_eq!(cx.set_field(mt, "__mode", v), LuaStatus::ErrLua);
                assert_eq!(cx.clear_error(), LuaStatus::Ok);
                assert_eq!(cx.mark_list(mt), LuaStatus::Ok);
                assert_eq!(cx.set_field(mt, "__mode", v), LuaStatus::ErrLua);
                assert_eq!(cx.clear_error(), LuaStatus::Ok);
                assert_eq!(cx.set_field(env, "exposed_mt", mt), LuaStatus::Ok);
                assert_eq!(cx.set_field(env, "exposed_target", target), LuaStatus::Ok);
                Ok(())
            });
            let prelude = Prelude::native(PackId::parse("guardkit").unwrap(), native);
            install_preludes(vm.lua(), &[prelude]).expect("prelude installs");
            let ok: bool = vm.eval(
                "local view_len = #exposed_mt\n\
                 return view_len == 0 and getmetatable(exposed_target) ~= nil",
            );
            assert!(ok);
        });
    }
}
