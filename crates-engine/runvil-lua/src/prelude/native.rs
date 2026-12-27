//! Native preludes and the handle-based Lua context (`LuaHost`, `LuaValue`,
//! `LuaKind`, `LuaMark`, `LuaIter`, `LuaStatus`, and `UserdataSpec`).
//!
//! A Pack's native prelude runs once per section VM in the Pack's prelude
//! environment table `env`, before any `lua_prelude` chunk runs in the
//! same environment. Every Lua operation goes through [`LuaHost`], which
//! wraps the Engine's own `mlua` state so lists share `lua.array_metatable()`,
//! `var` and `args` views keep their guards, `pairs` order stays
//! deterministic, and Lua errors never unwind across FFI.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{
    Function, LightUserData, Lua, LuaSerdeExt, MetaMethod, MultiValue, ObjectLike, Table, UserData,
    UserDataMethods, Value,
};
use runvil_types::{Error, ErrorCode};

use crate::error::{self, author_refusal, make_lua_runtime_error, root_text};
use crate::hardening::CancelHook;
use crate::json::{json_of_text, to_json};
use crate::order::{self, FirstRefusal, WalkPlace};
use crate::proxy::{Unsealed, unseal, view_data};

/// Maximum number of values passed to or returned from a single call.
pub const MAX_VALUES: usize = 255;

/// Maximum number of GC-traced Lua user values per userdata instance.
pub const MAX_USER_VALUES: u32 = 4;

/// Maximum bytes in a function/type name or error message.
pub const MAX_LINE_BYTES: usize = 1024;

/// Maximum bytes in a method or type segment name.
pub const MAX_NAME_BYTES: usize = 64;

/// Maximum bytes accepted by `from_json`.
const JSON_INPUT_LIMIT: usize = 8_388_608;

/// Status code returned by [`LuaHost`] operations, matching `RvStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LuaStatus {
    /// `RV_OK` (0).
    Ok = 0,
    /// `RV_ERR_LUA` (1): catchable Lua error held on the active frame.
    ErrLua = 1,
    /// `RV_ERR_FATAL` (2): sticky memory limit or cancellation failure.
    ErrFatal = 2,
    /// `RV_ERR_TYPE` (3): wrong value kind or userdata type.
    ErrType = 3,
    /// `RV_ERR_MISUSE` (4): contract misuse.
    ErrMisuse = 4,
}

impl LuaStatus {
    /// Converts a raw `u32` status code into [`LuaStatus`].
    #[must_use]
    pub const fn from_raw(raw: u32) -> LuaStatus {
        match raw {
            0 => LuaStatus::Ok,
            1 => LuaStatus::ErrLua,
            2 => LuaStatus::ErrFatal,
            3 => LuaStatus::ErrType,
            _ => LuaStatus::ErrMisuse,
        }
    }

    /// Returns the raw `u32` status code.
    #[must_use]
    pub const fn raw(self) -> u32 {
        self as u32
    }
}

/// Kind of a [`LuaValue`], matching `RvKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LuaKind {
    /// `RV_NIL` (0).
    Nil = 0,
    /// `RV_BOOLEAN` (1).
    Boolean = 1,
    /// `RV_INTEGER` (2).
    Integer = 2,
    /// `RV_NUMBER` (3).
    Number = 3,
    /// `RV_NULL` (4): `json.null`.
    Null = 4,
    /// `RV_LIGHTUSERDATA` (5).
    LightUserData = 5,
    /// `RV_STRING` (6).
    String = 6,
    /// `RV_TABLE` (7).
    Table = 7,
    /// `RV_FUNCTION` (8).
    Function = 8,
    /// `RV_USERDATA` (9).
    UserData = 9,
    /// `RV_OPAQUE` (10).
    Opaque = 10,
}

impl LuaKind {
    /// Converts a raw `u32` kind number into [`LuaKind`].
    #[must_use]
    pub const fn from_raw(raw: u32) -> Option<LuaKind> {
        match raw {
            0 => Some(LuaKind::Nil),
            1 => Some(LuaKind::Boolean),
            2 => Some(LuaKind::Integer),
            3 => Some(LuaKind::Number),
            4 => Some(LuaKind::Null),
            5 => Some(LuaKind::LightUserData),
            6 => Some(LuaKind::String),
            7 => Some(LuaKind::Table),
            8 => Some(LuaKind::Function),
            9 => Some(LuaKind::UserData),
            10 => Some(LuaKind::Opaque),
            _ => None,
        }
    }

    /// Returns the raw `u32` kind number.
    #[must_use]
    pub const fn raw(self) -> u32 {
        self as u32
    }

    /// Returns whether this kind stores an arena handle in `payload`.
    #[must_use]
    pub const fn is_handle(self) -> bool {
        matches!(
            self,
            LuaKind::String
                | LuaKind::Table
                | LuaKind::Function
                | LuaKind::UserData
                | LuaKind::Opaque
        )
    }
}

/// A tagged value passed across the native prelude boundary, matching
/// `RvValue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LuaValue {
    /// Value kind (`0..=10`).
    pub kind: u32,
    /// Reserved field (must be `0` on input).
    pub reserved: u32,
    /// Scalar bits or Engine-issued handle.
    pub payload: u64,
}

impl LuaValue {
    /// `nil`.
    #[must_use]
    pub const fn nil() -> LuaValue {
        LuaValue {
            kind: LuaKind::Nil.raw(),
            reserved: 0,
            payload: 0,
        }
    }

    /// `json.null`.
    #[must_use]
    pub const fn null() -> LuaValue {
        LuaValue {
            kind: LuaKind::Null.raw(),
            reserved: 0,
            payload: 0,
        }
    }

    /// A boolean value.
    #[must_use]
    pub const fn boolean(b: bool) -> LuaValue {
        LuaValue {
            kind: LuaKind::Boolean.raw(),
            reserved: 0,
            payload: b as u64,
        }
    }

    /// A 64-bit integer value.
    #[must_use]
    #[expect(clippy::cast_sign_loss, reason = "i64 bits stored in u64")]
    pub const fn integer(i: i64) -> LuaValue {
        LuaValue {
            kind: LuaKind::Integer.raw(),
            reserved: 0,
            payload: i as u64,
        }
    }

    /// A 64-bit float value.
    #[must_use]
    pub const fn number(n: f64) -> LuaValue {
        LuaValue {
            kind: LuaKind::Number.raw(),
            reserved: 0,
            payload: n.to_bits(),
        }
    }
}

/// An arena mark token (`RvMark`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LuaMark(pub u64);

/// A table iterator token (`RvIter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LuaIter(pub u64);

/// Callback signature for a native function or userdata method/metamethod.
pub type NativeCallback =
    Arc<dyn Fn(&mut LuaHost<'_>, &[LuaValue]) -> LuaStatus + Send + Sync + 'static>;

/// Specification of a Pack userdata type (`RvUserdataType`).
#[derive(Clone)]
pub struct UserdataSpec {
    /// Unique address identity of the Plugin's `RvUserdataType` struct.
    pub id: usize,
    /// Type name, such as `"url.Url"`, used for `getmetatable` and default
    /// `tostring`.
    pub name: String,
    /// Number of GC-traced Lua user values per instance (`0..=4`).
    pub user_values: u32,
    /// Named methods (`u:name(...)`).
    pub methods: HashMap<String, NativeCallback>,
    /// Optional `__index` fallback (`u.key`).
    pub index: Option<NativeCallback>,
    /// Optional `__newindex` (`u.key = v`).
    pub newindex: Option<NativeCallback>,
    /// Optional `__tostring`.
    pub tostring: Option<NativeCallback>,
    /// Optional `__eq`.
    pub eq: Option<NativeCallback>,
    /// Optional `__lt`.
    pub lt: Option<NativeCallback>,
    /// Optional `__le`.
    pub le: Option<NativeCallback>,
    /// Optional `__len`.
    pub len: Option<NativeCallback>,
    /// Optional `__call`.
    pub call: Option<NativeCallback>,
}

impl fmt::Debug for UserdataSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserdataSpec")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("user_values", &self.user_values)
            .finish_non_exhaustive()
    }
}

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

/// One active native prelude or native function call frame over a
/// section VM's [`Lua`].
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
    /// Runs `body` inside a fresh [`LuaHost`] frame for `RV_PACK_OPEN`,
    /// passing the `LuaHost` and the handle for `env`.
    ///
    /// # Errors
    /// Returns an [`Error`] if the prelude fails or raises an error.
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

    /// Returns this frame's opaque `RvCx.bits` token. Its numeric value
    /// depends on other active VMs and is not a deterministic run input.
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

    /// Records a misuse error and returns [`LuaStatus::ErrMisuse`].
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

    /// `RvLua::raise`: holds an author error with `message` and returns
    /// `RV_ERR_LUA`.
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

    /// `RvLua::error_message`: borrows the held error's message, valid
    /// until `clear_error` or the end of the call.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if a check fails.
    pub fn error_message(&mut self) -> Result<&str, LuaStatus> {
        if let Some(held) = &self.held_error {
            Ok(held.message.as_str())
        } else {
            Ok("")
        }
    }

    /// `RvLua::clear_error`: drops a held non-fatal error, or returns
    /// `RV_ERR_FATAL` when a fatal error is held.
    pub fn clear_error(&mut self) -> LuaStatus {
        if let Err(s) = self.check_fatal() {
            return s;
        }
        self.held_error = None;
        LuaStatus::Ok
    }

    /// `RvLua::check_cancel`: returns `RV_ERR_FATAL` when canceled.
    pub fn check_cancel(&mut self) -> LuaStatus {
        match self.check_fatal() {
            Ok(()) => LuaStatus::Ok,
            Err(s) => s,
        }
    }

    /// `RvLua::mark`: records the current position in the handle arena.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] if a fatal error is held.
    pub fn mark(&mut self) -> Result<LuaMark, LuaStatus> {
        self.check_fatal()?;
        let top = self.slots.last().map_or(self.cx_bits, |s| s.token);
        Ok(LuaMark(MARK_TAG | top))
    }

    /// `RvLua::release_to`: releases every handle created after `mark`.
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

    /// `RvLua::new_string`: copies `bytes` into a new Lua string handle.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if allocation fails.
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

    /// `RvLua::string_bytes`: borrows a string handle's cached bytes.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not a valid string handle.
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

    /// `RvLua::new_table`: creates a new table, marking it as a list when
    /// `flags` sets `1` (`RV_TABLE_LIST`).
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `flags` is invalid or allocation fails.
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

    /// `RvLua::mark_list`: marks `table` as a list with `json.array(t)`'s
    /// rules.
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
            Some(_) => self.raise("the table already has a metatable"),
        }
    }

    /// `RvLua::is_list`: returns whether `value` is a table marked with the
    /// Engine's list metatable.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is an invalid handle.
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

    /// `RvLua::get`: `object[key]`, running `__index`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `object` cannot be indexed or `__index`
    /// raises.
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

    /// `RvLua::get_field`: `object[name]`, running `__index`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `object` cannot be indexed or `__index`
    /// raises.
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

    /// `RvLua::raw_get`: `table[key]` without metamethods. Read the same
    /// backing table as raw length and iteration for Engine views.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table.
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

    /// `RvLua::set`: `object[key] = value`, running `__newindex`.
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

    /// `RvLua::set_field`: `object[name] = value`, running `__newindex`.
    pub fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus {
        match self.field(object, name) {
            Ok((obj, key)) => self.set_resolved(obj, key, value),
            Err(s) => s,
        }
    }

    /// `RvLua::raw_len`: a table's border length without `__len`, unsealing
    /// table-backed Engine views.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table.
    pub fn raw_len(&mut self, table: LuaValue) -> Result<i64, LuaStatus> {
        self.check_fatal()?;
        let val = self.resolve_value(table)?;
        let Value::Table(t) = val else {
            return Err(self.type_error(format!("expected table, got {}", val.type_name())));
        };
        let data = view_data(self.lua, &t).map_err(|err| self.lua_error(err))?;
        Ok(i64::try_from(data.raw_len()).unwrap_or(i64::MAX))
    }

    /// `RvLua::set_metatable`: sets `metatable` (`table` or `nil`) on
    /// `table`, honoring `__metatable` protection and refusing `__gc`,
    /// `__mode`, and `__close`.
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
        if let Some(existing) = t.metatable() {
            match existing.raw_get::<Value>("__metatable") {
                Ok(Value::Nil) => {}
                Ok(_) => return self.raise("cannot change a protected metatable"),
                Err(err) => return self.lua_error(err),
            }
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
        match t.set_metatable(mt_opt) {
            Ok(()) => LuaStatus::Ok,
            Err(err) => self.lua_error(err),
        }
    }

    /// `RvLua::raw_equal`: `rawequal(a, b)` without metamethods.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if either handle is invalid.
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

    /// `RvLua::iter_begin`: captures `table`'s keys once in the Engine's
    /// deterministic `pairs` order.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table or holds an
    /// unorderable key.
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
                Err(type_name) => unplaced.refuse(&k, type_name),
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

    /// `RvLua::iter_next`: returns `Ok(Some((key, value)))` for the next
    /// live entry, or `Ok(None)` at the end of the walk.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `iter` is invalid.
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

    /// `RvLua::new_function`: wraps `callback` and `drop_guard` in an
    /// `mlua::Function`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `name` is invalid or allocation fails.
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

    /// `RvLua::call`: calls `callee` with `args`, keeping `nresults`
    /// results and filling missing ones with `nil`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `callee` is not callable or raises.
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

    /// `RvLua::return_values`: sets the current Pack function's return
    /// values. Refused inside `RV_PACK_OPEN`.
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

    /// `RvLua::new_userdata`: creates a userdata instance of `spec` holding
    /// `data` and `drop_guard`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `spec` is invalid or allocation fails.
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

    /// `RvLua::userdata_data`: returns the `data` pointer of an instance of
    /// `type_id`, or `RV_ERR_TYPE` for any other value or userdata type.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not an instance of `type_id`.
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

    /// `RvLua::get_user_value`: reads user-value slot `index` (`0..user_values`).
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not an instance of `type_id` or
    /// `index` is out of bounds.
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

    /// `RvLua::set_user_value`: writes `item` to user-value slot `index`
    /// (`0..user_values`).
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

    /// `RvLua::from_json`: parses `json` using `json.decode`'s rules,
    /// prefixing errors with `who`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `json` is invalid or exceeds limits.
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

    /// `RvLua::to_json`: encodes `value` using `json.encode`'s strict rules
    /// (reading through Engine views), prefixing errors with `who`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` cannot be encoded as JSON.
    pub fn to_json(&mut self, who: &str, value: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.check_fatal()?;
        if who.is_empty() || who.len() > MAX_LINE_BYTES {
            return Err(self.misuse("who must be 1 to 1024 bytes"));
        }
        let val = self.resolve_value(value)?;
        let json = to_json(self.lua, who, false, &val).map_err(|err| self.lua_error(err))?;
        let bytes = serde_json::to_vec(&json)
            // lint-allow(flattened-error): author_refusal structures the serialization failure for Lua pcall
            .map_err(|err| self.lua_error(author_refusal(format!("{who}: {err}"))))?;
        drop(json);
        self.new_owned_string(bytes)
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
        let status = match panic::catch_unwind(AssertUnwindSafe(|| callback(&mut cx, &arg_handles)))
        {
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
        LuaHost, LuaIter, LuaKind, LuaMark, LuaStatus, LuaValue, MARK_TAG, UserdataSpec,
        issue_token,
    };
    use crate::prelude::{attach_native, install_preludes, native_prelude};
    use crate::test_vm::TestVm;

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
                Arc::new(|h: &mut super::LuaHost<'_>, args: &[LuaValue]| {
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

        let prelude = attach_native(
            Prelude::new(
                PackId::parse("kit").expect("valid Pack id"),
                "kit.wrapped = kit.id .. '-lua'",
            ),
            native,
        );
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
        let prelude = attach_native(Prelude::new(PackId::parse("walk").unwrap(), ""), native);
        let vm = TestVm::new().build();
        install_preludes(vm.lua(), &[prelude]).expect("prelude installs");
        let walked: bool = vm.eval("assert(k == json.null); return walked");
        assert!(walked);
    }
}
