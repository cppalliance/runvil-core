//! `runvil-prelude` - the VM-independent native prelude contract shared by
//! the Plugin contract, the Plugin loader, and the Engine's Lua VM.
//!
//! A Pack's native prelude runs once per section VM on the Pack's prelude
//! environment table before any Lua source prelude runs in that same
//! environment. [`PreludeOps`] defines the handle-based callback interface
//! that the Engine implements over its Lua state and that the Plugin loader
//! exposes across the C contract (`RV_PACK_OPEN` and `RvLua`). [`PreludeFrame`]
//! wraps a mutable [`PreludeOps`] reference behind a thin handle for callback
//! frames, [`NativePrelude`] holds the typed opener returned by a Pack, and
//! [`LuaValue`], [`LuaKind`], [`LuaStatus`], [`LuaMark`], [`LuaIter`], and
//! [`UserdataSpec`] carry values and userdata registrations across the
//! boundary without linking a Lua VM into [`NativePrelude`] consumers.
//!
//! ## Invariants
//!
//! - Depends only on `runvil-types` among workspace crates and links no Lua
//!   VM, async runtime, or C library.
//! - Scalar [`LuaValue`] constructors preserve exact bit patterns and set
//!   `reserved` to `0`.
//! - [`PreludeFrame`] forwards every operation directly to its underlying
//!   [`PreludeOps`] implementation without caching or reordering calls.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use runvil_types::PackId;

/// Maximum number of values passed to or returned from a single call.
pub const MAX_VALUES: usize = 255;

/// Maximum number of GC-traced Lua user values per userdata instance.
pub const MAX_USER_VALUES: u32 = 4;

/// Maximum bytes in a function/type name or error message.
pub const MAX_LINE_BYTES: usize = 1024;

/// Maximum bytes in a method or type segment name.
pub const MAX_NAME_BYTES: usize = 64;

/// Status code returned by [`PreludeFrame`] operations, matching `RvStatus`.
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
    Arc<dyn Fn(&mut PreludeFrame<'_>, &[LuaValue]) -> LuaStatus + Send + Sync + 'static>;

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

/// VM-backed operations exposed to a native prelude or native callback frame.
pub trait PreludeOps {
    /// Returns this frame's opaque `RvCx.bits` token.
    fn cx_bits(&self) -> u64;
    /// Records a contract misuse error and returns [`LuaStatus::ErrMisuse`]
    /// (or [`LuaStatus::ErrFatal`] if a fatal error is active).
    fn misuse(&mut self, message: &str) -> LuaStatus;
    /// Holds an author error with `message` and returns [`LuaStatus::ErrLua`].
    fn raise(&mut self, message: &str) -> LuaStatus;
    /// Borrows the held error's message, valid until `clear_error` or the end
    /// of the call.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if a check fails.
    fn error_message(&mut self) -> Result<&str, LuaStatus>;
    /// Drops a held non-fatal error, or returns [`LuaStatus::ErrFatal`] when a
    /// fatal error is held.
    fn clear_error(&mut self) -> LuaStatus;
    /// Returns [`LuaStatus::ErrFatal`] when canceled or out of memory.
    fn check_cancel(&mut self) -> LuaStatus;
    /// Records the current position in the handle arena.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] if a fatal error is held.
    fn mark(&mut self) -> Result<LuaMark, LuaStatus>;
    /// Releases every handle created after `mark`.
    fn release_to(&mut self, mark: LuaMark) -> LuaStatus;
    /// Copies `bytes` into a new Lua string handle.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if allocation fails.
    fn new_string(&mut self, bytes: &[u8]) -> Result<LuaValue, LuaStatus>;
    /// Borrows a string handle's cached bytes.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not a valid string handle.
    fn string_bytes(&mut self, value: LuaValue) -> Result<&[u8], LuaStatus>;
    /// Creates a new table, marking it as a list when `flags` sets `1`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `flags` is invalid or allocation fails.
    fn new_table(
        &mut self,
        list_hint: u32,
        field_hint: u32,
        flags: u32,
    ) -> Result<LuaValue, LuaStatus>;
    /// Marks `table` as a list.
    fn mark_list(&mut self, table: LuaValue) -> LuaStatus;
    /// Returns whether `value` is a table marked as a list.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is an invalid handle.
    fn is_list(&mut self, value: LuaValue) -> Result<bool, LuaStatus>;
    /// Reads `object[key]`, running `__index`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `object` cannot be indexed or `__index` raises.
    fn get(&mut self, object: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus>;
    /// Reads `object[name]`, running `__index`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `object` cannot be indexed or `__index` raises.
    fn get_field(&mut self, object: LuaValue, name: &str) -> Result<LuaValue, LuaStatus>;
    /// Reads `table[key]` without metamethods.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table.
    fn raw_get(&mut self, table: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus>;
    /// Writes `object[key] = value`, running `__newindex`.
    fn set(&mut self, object: LuaValue, key: LuaValue, value: LuaValue) -> LuaStatus;
    /// Writes `object[name] = value`, running `__newindex`.
    fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus;
    /// Returns `table`'s border length without `__len`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table.
    fn raw_len(&mut self, table: LuaValue) -> Result<i64, LuaStatus>;
    /// Sets `metatable` (`table` or `nil`) on `table`.
    fn set_metatable(&mut self, table: LuaValue, metatable: LuaValue) -> LuaStatus;
    /// Compares `a` and `b` without metamethods.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if either handle is invalid.
    fn raw_equal(&mut self, a: LuaValue, b: LuaValue) -> Result<bool, LuaStatus>;
    /// Captures `table`'s keys once in deterministic `pairs` order.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table or holds an unorderable key.
    fn iter_begin(&mut self, table: LuaValue) -> Result<LuaIter, LuaStatus>;
    /// Returns the next live `(key, value)` pair, or `Ok(None)` when done.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `iter` is invalid.
    fn iter_next(&mut self, iter: LuaIter) -> Result<Option<(LuaValue, LuaValue)>, LuaStatus>;
    /// Wraps `callback` and `drop_guard` in a callable Lua function handle.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `name` is invalid or allocation fails.
    fn new_function(
        &mut self,
        name: &str,
        callback: NativeCallback,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus>;
    /// Calls `callee` with `args`, keeping `nresults` results.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `callee` is not callable or raises.
    fn call(
        &mut self,
        callee: LuaValue,
        args: &[LuaValue],
        nresults: usize,
    ) -> Result<Vec<LuaValue>, LuaStatus>;
    /// Sets the current Pack function's return values.
    fn return_values(&mut self, values: &[LuaValue]) -> LuaStatus;
    /// Creates a userdata instance of `spec` holding `data` and `drop_guard`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `spec` is invalid or allocation fails.
    fn new_userdata(
        &mut self,
        spec: Arc<UserdataSpec>,
        data: *mut c_void,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus>;
    /// Returns the `data` pointer of an instance of `type_id`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not an instance of `type_id`.
    fn userdata_data(&mut self, value: LuaValue, type_id: usize) -> Result<*mut c_void, LuaStatus>;
    /// Reads user-value slot `index` (`0..user_values`).
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not an instance of `type_id` or `index` is out of bounds.
    fn get_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
    ) -> Result<LuaValue, LuaStatus>;
    /// Writes `item` to user-value slot `index` (`0..user_values`).
    fn set_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
        item: LuaValue,
    ) -> LuaStatus;
    /// Parses `json` into a Lua value handle, prefixing errors with `who`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `json` is invalid or exceeds limits.
    #[expect(
        clippy::wrong_self_convention,
        reason = "matches RvLua::from_json which mutates the active frame"
    )]
    fn from_json(&mut self, who: &str, json: &str) -> Result<LuaValue, LuaStatus>;
    /// Encodes `value` as compact JSON text in a Lua string handle, prefixing errors with `who`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` cannot be encoded as JSON.
    fn to_json(&mut self, who: &str, value: LuaValue) -> Result<LuaValue, LuaStatus>;
}

/// Active native prelude or callback frame wrapping a [`PreludeOps`] implementation.
pub struct PreludeFrame<'a>(&'a mut dyn PreludeOps);

impl fmt::Debug for PreludeFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreludeFrame")
            .field("cx_bits", &self.0.cx_bits())
            .finish_non_exhaustive()
    }
}

impl<'a> PreludeFrame<'a> {
    /// Wraps `ops` in a [`PreludeFrame`] for the duration of one opener or callback call.
    #[must_use]
    pub fn new(ops: &'a mut dyn PreludeOps) -> Self {
        Self(ops)
    }

    /// Returns this frame's opaque `RvCx.bits` token.
    #[must_use]
    pub fn cx_bits(&self) -> u64 {
        self.0.cx_bits()
    }

    /// Records a contract misuse error and returns [`LuaStatus::ErrMisuse`].
    pub fn misuse(&mut self, message: impl AsRef<str>) -> LuaStatus {
        self.0.misuse(message.as_ref())
    }

    /// Holds an author error with `message` and returns [`LuaStatus::ErrLua`].
    pub fn raise(&mut self, message: &str) -> LuaStatus {
        self.0.raise(message)
    }

    /// Borrows the held error's message.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if a check fails.
    pub fn error_message(&mut self) -> Result<&str, LuaStatus> {
        self.0.error_message()
    }

    /// Drops a held non-fatal error.
    pub fn clear_error(&mut self) -> LuaStatus {
        self.0.clear_error()
    }

    /// Returns [`LuaStatus::ErrFatal`] when canceled or out of memory.
    pub fn check_cancel(&mut self) -> LuaStatus {
        self.0.check_cancel()
    }

    /// Records the current position in the handle arena.
    ///
    /// # Errors
    /// Returns [`LuaStatus::ErrFatal`] if a fatal error is held.
    pub fn mark(&mut self) -> Result<LuaMark, LuaStatus> {
        self.0.mark()
    }

    /// Releases every handle created after `mark`.
    pub fn release_to(&mut self, mark: LuaMark) -> LuaStatus {
        self.0.release_to(mark)
    }

    /// Copies `bytes` into a new Lua string handle.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if allocation fails.
    pub fn new_string(&mut self, bytes: &[u8]) -> Result<LuaValue, LuaStatus> {
        self.0.new_string(bytes)
    }

    /// Borrows a string handle's cached bytes.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not a valid string handle.
    pub fn string_bytes(&mut self, value: LuaValue) -> Result<&[u8], LuaStatus> {
        self.0.string_bytes(value)
    }

    /// Creates a new table, marking it as a list when `flags` sets `1`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `flags` is invalid or allocation fails.
    pub fn new_table(
        &mut self,
        list_hint: u32,
        field_hint: u32,
        flags: u32,
    ) -> Result<LuaValue, LuaStatus> {
        self.0.new_table(list_hint, field_hint, flags)
    }

    /// Marks `table` as a list.
    pub fn mark_list(&mut self, table: LuaValue) -> LuaStatus {
        self.0.mark_list(table)
    }

    /// Returns whether `value` is a table marked as a list.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is an invalid handle.
    pub fn is_list(&mut self, value: LuaValue) -> Result<bool, LuaStatus> {
        self.0.is_list(value)
    }

    /// Reads `object[key]`, running `__index`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `object` cannot be indexed or `__index` raises.
    pub fn get(&mut self, object: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.0.get(object, key)
    }

    /// Reads `object[name]`, running `__index`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `object` cannot be indexed or `__index` raises.
    pub fn get_field(&mut self, object: LuaValue, name: &str) -> Result<LuaValue, LuaStatus> {
        self.0.get_field(object, name)
    }

    /// Reads `table[key]` without metamethods.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table.
    pub fn raw_get(&mut self, table: LuaValue, key: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.0.raw_get(table, key)
    }

    /// Writes `object[key] = value`, running `__newindex`.
    pub fn set(&mut self, object: LuaValue, key: LuaValue, value: LuaValue) -> LuaStatus {
        self.0.set(object, key, value)
    }

    /// Writes `object[name] = value`, running `__newindex`.
    pub fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus {
        self.0.set_field(object, name, value)
    }

    /// Returns `table`'s border length without `__len`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table.
    pub fn raw_len(&mut self, table: LuaValue) -> Result<i64, LuaStatus> {
        self.0.raw_len(table)
    }

    /// Sets `metatable` (`table` or `nil`) on `table`.
    pub fn set_metatable(&mut self, table: LuaValue, metatable: LuaValue) -> LuaStatus {
        self.0.set_metatable(table, metatable)
    }

    /// Compares `a` and `b` without metamethods.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if either handle is invalid.
    pub fn raw_equal(&mut self, a: LuaValue, b: LuaValue) -> Result<bool, LuaStatus> {
        self.0.raw_equal(a, b)
    }

    /// Captures `table`'s keys once in deterministic `pairs` order.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `table` is not a table or holds an unorderable key.
    pub fn iter_begin(&mut self, table: LuaValue) -> Result<LuaIter, LuaStatus> {
        self.0.iter_begin(table)
    }

    /// Returns the next live `(key, value)` pair, or `Ok(None)` when done.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `iter` is invalid.
    pub fn iter_next(&mut self, iter: LuaIter) -> Result<Option<(LuaValue, LuaValue)>, LuaStatus> {
        self.0.iter_next(iter)
    }

    /// Wraps `callback` and `drop_guard` in a callable Lua function handle.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `name` is invalid or allocation fails.
    pub fn new_function(
        &mut self,
        name: &str,
        callback: NativeCallback,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        self.0.new_function(name, callback, drop_guard)
    }

    /// Calls `callee` with `args`, keeping `nresults` results.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `callee` is not callable or raises.
    pub fn call(
        &mut self,
        callee: LuaValue,
        args: &[LuaValue],
        nresults: usize,
    ) -> Result<Vec<LuaValue>, LuaStatus> {
        self.0.call(callee, args, nresults)
    }

    /// Sets the current Pack function's return values.
    pub fn return_values(&mut self, values: &[LuaValue]) -> LuaStatus {
        self.0.return_values(values)
    }

    /// Creates a userdata instance of `spec` holding `data` and `drop_guard`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `spec` is invalid or allocation fails.
    pub fn new_userdata(
        &mut self,
        spec: Arc<UserdataSpec>,
        data: *mut c_void,
        drop_guard: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        self.0.new_userdata(spec, data, drop_guard)
    }

    /// Returns the `data` pointer of an instance of `type_id`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not an instance of `type_id`.
    pub fn userdata_data(
        &mut self,
        value: LuaValue,
        type_id: usize,
    ) -> Result<*mut c_void, LuaStatus> {
        self.0.userdata_data(value, type_id)
    }

    /// Reads user-value slot `index` (`0..user_values`).
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` is not an instance of `type_id` or `index` is out of bounds.
    pub fn get_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
    ) -> Result<LuaValue, LuaStatus> {
        self.0.get_user_value(value, type_id, user_values, index)
    }

    /// Writes `item` to user-value slot `index` (`0..user_values`).
    pub fn set_user_value(
        &mut self,
        value: LuaValue,
        type_id: usize,
        user_values: u32,
        index: u32,
        item: LuaValue,
    ) -> LuaStatus {
        self.0
            .set_user_value(value, type_id, user_values, index, item)
    }

    /// Parses `json` into a Lua value handle, prefixing errors with `who`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `json` is invalid or exceeds limits.
    pub fn from_json(&mut self, who: &str, json: &str) -> Result<LuaValue, LuaStatus> {
        self.0.from_json(who, json)
    }

    /// Encodes `value` as compact JSON text in a Lua string handle, prefixing errors with `who`.
    ///
    /// # Errors
    /// Returns [`LuaStatus`] if `value` cannot be encoded as JSON.
    pub fn to_json(&mut self, who: &str, value: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.0.to_json(who, value)
    }
}

type OpenFn = dyn Fn(&mut PreludeFrame<'_>, LuaValue, &PackId) -> Result<(), String> + Send + Sync;

/// A Pack's native prelude opener, invoked once per section VM of a prompt
/// that declares the Pack under `uses:`.
#[derive(Clone)]
pub struct NativePrelude(Arc<OpenFn>);

impl fmt::Debug for NativePrelude {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NativePrelude").finish_non_exhaustive()
    }
}

/// Reports whether two native prelude handles share the same opener allocation.
#[must_use]
pub fn same_native_prelude(a: &NativePrelude, b: &NativePrelude) -> bool {
    Arc::ptr_eq(&a.0, &b.0)
}

/// Runs `opener` against `frame` and `env` for `pack_id`.
///
/// Kept as a free function rather than a method on [`NativePrelude`] so
/// [`NativePrelude`] stays an opaque token when re-exported on public facades.
///
/// # Errors
/// Returns the failure reason when the opener refuses or fails.
pub fn open_native_prelude(
    opener: &NativePrelude,
    frame: &mut PreludeFrame<'_>,
    env: LuaValue,
    pack_id: &PackId,
) -> Result<(), String> {
    (opener.0)(frame, env, pack_id)
}

/// Wraps a Pack's opener closure in a [`NativePrelude`] without exposing Lua
/// VM types on the Plugin contract.
#[must_use]
pub fn native_prelude<F>(open: F) -> NativePrelude
where
    F: Fn(&mut PreludeFrame<'_>, LuaValue, &PackId) -> Result<(), String> + Send + Sync + 'static,
{
    NativePrelude(Arc::new(open))
}

#[cfg(test)]
#[path = "lib-tests.rs"]
mod tests;
