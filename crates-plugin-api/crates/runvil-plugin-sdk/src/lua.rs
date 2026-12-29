//! Safe Rust wrappers over [`RvLua`] and [`RvCx`] for a Pack's native
//! prelude ([`Pack::open`](crate::Pack::open)) and the functions and
//! userdata it installs into a section VM.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::panic::{self, AssertUnwindSafe};
use std::{fmt, ptr, slice};

use runvil_plugin_sys::{
    RV_BOOLEAN, RV_ERR_FATAL, RV_ERR_LUA, RV_ERR_MISUSE, RV_ERR_TYPE, RV_FUNCTION, RV_INTEGER,
    RV_LIGHTUSERDATA, RV_MAX_VALUES, RV_NIL, RV_NULL, RV_NUMBER, RV_OK, RV_STRING, RV_TABLE,
    RV_TABLE_LIST, RV_USERDATA, RvBytes, RvCx, RvIter, RvKind, RvLua, RvMark, RvStatus, RvStr,
    RvUserdataType, RvValue,
};

use crate::entry::{contain, panic_message, rv_str, size_field};

/// The kind of a [`LuaValue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LuaKind {
    /// `nil`.
    Nil,
    /// A boolean (`true` or `false`).
    Boolean,
    /// A 64-bit signed integer.
    Integer,
    /// A 64-bit floating-point number.
    Number,
    /// `json.null`.
    Null,
    /// A raw light userdata pointer (`*mut c_void`).
    LightUserData,
    /// A Lua string handle.
    String,
    /// A Lua table handle.
    Table,
    /// A Lua function handle.
    Function,
    /// A Lua userdata handle.
    UserData,
    /// A coroutine or any other Lua value handle.
    Opaque,
}

impl LuaKind {
    /// Converts the contract's `raw` kind number into [`LuaKind`].
    #[must_use]
    pub const fn from_raw(raw: RvKind) -> LuaKind {
        match raw {
            RV_NIL => LuaKind::Nil,
            RV_BOOLEAN => LuaKind::Boolean,
            RV_INTEGER => LuaKind::Integer,
            RV_NUMBER => LuaKind::Number,
            RV_NULL => LuaKind::Null,
            RV_LIGHTUSERDATA => LuaKind::LightUserData,
            RV_STRING => LuaKind::String,
            RV_TABLE => LuaKind::Table,
            RV_FUNCTION => LuaKind::Function,
            RV_USERDATA => LuaKind::UserData,
            _ => LuaKind::Opaque,
        }
    }

    /// Returns the type name the Engine's messages use for this kind, such
    /// as `"string"` or `"integer"`.
    #[must_use]
    pub const fn type_name(self) -> &'static str {
        match self {
            LuaKind::Nil => "nil",
            LuaKind::Boolean => "boolean",
            LuaKind::Integer => "integer",
            LuaKind::Number => "number",
            LuaKind::Null | LuaKind::LightUserData => "lightuserdata",
            LuaKind::String => "string",
            LuaKind::Table => "table",
            LuaKind::Function => "function",
            LuaKind::UserData => "userdata",
            LuaKind::Opaque => "other",
        }
    }
}

/// One Lua value bound to the active [`LuaPrelude`] call `'a`.
///
/// Scalars (`nil`, booleans, integers, floats, `json.null`, and light
/// userdata) sit in place. Strings, tables, functions, and userdata hold
/// an Engine-checked handle valid until the call returns or
/// [`LuaPrelude::release_to`] releases it.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LuaValue<'a> {
    raw: RvValue,
    _call: PhantomData<&'a ()>,
}

impl<'a> LuaValue<'a> {
    /// Wraps a raw [`RvValue`] for the active call `'a`.
    #[must_use]
    pub const fn from_raw(raw: RvValue) -> LuaValue<'a> {
        LuaValue {
            raw,
            _call: PhantomData,
        }
    }

    /// Returns the underlying [`RvValue`].
    #[must_use]
    pub const fn raw(self) -> RvValue {
        self.raw
    }

    /// `nil`.
    #[must_use]
    pub const fn nil() -> LuaValue<'a> {
        LuaValue::from_raw(RvValue {
            kind: RV_NIL,
            reserved: 0,
            payload: 0,
        })
    }

    /// `json.null`.
    #[must_use]
    pub const fn null() -> LuaValue<'a> {
        LuaValue::from_raw(RvValue {
            kind: RV_NULL,
            reserved: 0,
            payload: 0,
        })
    }

    /// A boolean value.
    #[must_use]
    pub const fn boolean(value: bool) -> LuaValue<'a> {
        LuaValue::from_raw(RvValue {
            kind: RV_BOOLEAN,
            reserved: 0,
            payload: value as u64,
        })
    }

    /// A 64-bit integer value.
    #[must_use]
    #[expect(
        clippy::cast_sign_loss,
        reason = "the bit pattern of i64 is stored losslessly in u64"
    )]
    pub const fn integer(value: i64) -> LuaValue<'a> {
        LuaValue::from_raw(RvValue {
            kind: RV_INTEGER,
            reserved: 0,
            payload: value as u64,
        })
    }

    /// A 64-bit floating-point number value.
    #[must_use]
    pub const fn number(value: f64) -> LuaValue<'a> {
        LuaValue::from_raw(RvValue {
            kind: RV_NUMBER,
            reserved: 0,
            payload: value.to_bits(),
        })
    }

    /// A raw light userdata pointer value.
    #[must_use]
    pub fn light_userdata(ptr: *mut c_void) -> LuaValue<'a> {
        LuaValue::from_raw(RvValue {
            kind: RV_LIGHTUSERDATA,
            reserved: 0,
            payload: ptr.expose_provenance() as u64,
        })
    }

    /// Returns this value's [`LuaKind`].
    #[must_use]
    pub const fn kind(self) -> LuaKind {
        LuaKind::from_raw(self.raw.kind)
    }

    /// Returns `true` when this value is `nil`.
    #[must_use]
    pub const fn is_nil(self) -> bool {
        self.raw.kind == RV_NIL
    }

    /// Returns `true` when this value is `json.null`.
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.raw.kind == RV_NULL
    }

    /// Returns the boolean when `kind` is [`LuaKind::Boolean`].
    #[must_use]
    pub const fn as_boolean(self) -> Option<bool> {
        if self.raw.kind == RV_BOOLEAN {
            Some(self.raw.payload != 0)
        } else {
            None
        }
    }

    /// Returns the integer when `kind` is [`LuaKind::Integer`].
    #[must_use]
    #[expect(
        clippy::cast_possible_wrap,
        reason = "restores the i64 bit pattern stored in payload"
    )]
    pub const fn as_integer(self) -> Option<i64> {
        if self.raw.kind == RV_INTEGER {
            Some(self.raw.payload as i64)
        } else {
            None
        }
    }

    /// Returns the float when `kind` is [`LuaKind::Number`].
    #[must_use]
    pub const fn as_number(self) -> Option<f64> {
        if self.raw.kind == RV_NUMBER {
            Some(f64::from_bits(self.raw.payload))
        } else {
            None
        }
    }

    /// Returns the light userdata pointer when `kind` is
    /// [`LuaKind::LightUserData`].
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "pointer provenance fits in usize on target platforms"
    )]
    pub fn as_light_userdata(self) -> Option<*mut c_void> {
        if self.raw.kind == RV_LIGHTUSERDATA {
            Some(ptr::with_exposed_provenance_mut(self.raw.payload as usize))
        } else {
            None
        }
    }
}

/// Why an [`RvLua`] operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaError {
    status: RvStatus,
    message: String,
}

impl LuaError {
    /// Creates an author error that raises `message` in Lua (`RV_ERR_LUA`).
    #[must_use]
    pub fn new(message: impl Into<String>) -> LuaError {
        LuaError {
            status: RV_ERR_LUA,
            message: message.into(),
        }
    }

    /// Creates an error from a non-OK `status` and `message`.
    #[must_use]
    pub fn from_status(status: RvStatus, message: impl Into<String>) -> LuaError {
        LuaError {
            status,
            message: message.into(),
        }
    }

    /// Returns the contract status code (`RV_ERR_LUA`, `RV_ERR_FATAL`,
    /// `RV_ERR_TYPE`, or `RV_ERR_MISUSE`).
    #[must_use]
    pub const fn status(&self) -> RvStatus {
        self.status
    }

    /// Returns `true` when the failure is a sticky fatal error
    /// (`RV_ERR_FATAL`, memory limit or run cancellation).
    #[must_use]
    pub const fn is_fatal(&self) -> bool {
        self.status == RV_ERR_FATAL
    }

    /// Returns the error message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for LuaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LuaError {}

/// One active Lua call context: lends safe methods over the Engine's
/// [`RvLua`] table during [`Pack::open`](crate::Pack::open) or an
/// installed function or userdata callback.
#[derive(Clone, Copy)]
pub struct LuaPrelude<'a> {
    cx: RvCx,
    lua: &'a RvLua,
}

impl fmt::Debug for LuaPrelude<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LuaPrelude")
            .field("cx", &self.cx)
            .finish_non_exhaustive()
    }
}

impl<'a> LuaPrelude<'a> {
    /// Wraps the call context `cx` and the Host's `lua` table.
    ///
    /// # Safety
    /// `lua` must point to a valid [`RvLua`] table for `'a`, and `cx` must
    /// be the active call context on the current thread.
    #[must_use]
    pub unsafe fn from_raw(cx: RvCx, lua: *const RvLua) -> LuaPrelude<'a> {
        LuaPrelude {
            cx,
            // SAFETY: the caller guarantees `lua` is valid for `'a`.
            lua: unsafe { &*lua },
        }
    }

    /// Returns the raw [`RvCx`] token of this call.
    #[must_use]
    pub const fn raw_cx(&self) -> RvCx {
        self.cx
    }

    /// Returns the raw [`RvLua`] table of this call.
    #[must_use]
    pub const fn raw_lua(&self) -> &'a RvLua {
        self.lua
    }

    /// Raises `error` on this call context and returns its [`RvStatus`]
    /// for an `extern "C"` callback to return to the Engine.
    #[must_use]
    pub fn finish(&self, result: Result<(), LuaError>) -> RvStatus {
        match result {
            Ok(()) => RV_OK,
            Err(error) => {
                if !error.message.is_empty() && error.status == RV_ERR_LUA {
                    // SAFETY: `self.cx` is the active call and the string
                    // outlives `raise`.
                    let status = unsafe { (self.lua.raise)(self.cx, rv_str(&error.message)) };
                    if status != RV_OK {
                        return status;
                    }
                }
                if error.status == RV_OK {
                    RV_ERR_LUA
                } else {
                    error.status
                }
            }
        }
    }

    /// Checks `status`, reading the held `error_message` on failure.
    fn check(&self, status: RvStatus) -> Result<(), LuaError> {
        if status == RV_OK {
            return Ok(());
        }
        let mut msg = RvStr {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: `self.cx` is active and `msg` is writable.
        let text = if unsafe { (self.lua.error_message)(self.cx, &raw mut msg) } == RV_OK
            && msg.len > 0
            && !msg.ptr.is_null()
        {
            // SAFETY: the Engine keeps the error message bytes valid until
            // `clear_error` or the end of the call.
            let bytes = unsafe { slice::from_raw_parts(msg.ptr.cast::<u8>(), msg.len) };
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            format!("lua status {status}")
        };
        Err(LuaError::from_status(status, text))
    }

    /// Clears a held non-fatal error on this context so later calls can
    /// proceed.
    ///
    /// # Errors
    /// Returns [`LuaError`] with `RV_ERR_FATAL` when a fatal error is held.
    pub fn clear_error(&self) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is the active call context.
        let status = unsafe { (self.lua.clear_error)(self.cx) };
        self.check(status)
    }

    /// Polls whether the run has been canceled.
    ///
    /// # Errors
    /// Returns [`LuaError`] with `RV_ERR_FATAL` when the run is canceled.
    pub fn check_cancel(&self) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is the active call context.
        let status = unsafe { (self.lua.check_cancel)(self.cx) };
        self.check(status)
    }

    /// Marks the current position in the call's handle arena.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the arena mark fails.
    pub fn mark(&self) -> Result<RvMark, LuaError> {
        let mut out = RvMark { bits: 0 };
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.mark)(self.cx, &raw mut out) };
        self.check(status)?;
        Ok(out)
    }

    /// Releases every handle created after `mark`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `mark` does not belong to this call.
    pub fn release_to(&self, mark: RvMark) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is the active call context.
        let status = unsafe { (self.lua.release_to)(self.cx, mark) };
        self.check(status)
    }

    /// Copies `bytes` into a new Lua string.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the allocation fails.
    pub fn new_string(&self, bytes: impl AsRef<[u8]>) -> Result<LuaValue<'a>, LuaError> {
        let slice = bytes.as_ref();
        let raw_bytes = RvBytes {
            ptr: slice.as_ptr(),
            len: slice.len(),
        };
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `slice` outlives `new_string`.
        let status = unsafe { (self.lua.new_string)(self.cx, raw_bytes, &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Copies the bytes of a Lua string handle into an owned `Vec<u8>`.
    ///
    /// # Errors
    /// Returns [`LuaError`] (`RV_ERR_TYPE`) when `string` is not an
    /// `RV_STRING`.
    pub fn string_bytes(&self, string: LuaValue<'a>) -> Result<Vec<u8>, LuaError> {
        let mut out = RvBytes {
            ptr: ptr::null(),
            len: 0,
        };
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.string_bytes)(self.cx, string.raw(), &raw mut out) };
        self.check(status)?;
        if out.len == 0 || out.ptr.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: the Engine keeps the string's bytes valid for the
        // duration of this call while `string` is live.
        Ok(unsafe { slice::from_raw_parts(out.ptr, out.len) }.to_vec())
    }

    /// Copies a Lua string handle as an owned UTF-8 `String`.
    ///
    /// # Errors
    /// Returns [`LuaError`] when `string` is not a string or is not valid
    /// UTF-8.
    pub fn string_str(&self, string: LuaValue<'a>) -> Result<String, LuaError> {
        let bytes = self.string_bytes(string)?;
        String::from_utf8(bytes).map_err(|_| LuaError::new("string is not valid UTF-8"))
    }

    /// Creates a new Lua table, marking it as a list when `is_list` is
    /// `true`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the allocation fails.
    pub fn new_table(
        &self,
        list_hint: u32,
        field_hint: u32,
        is_list: bool,
    ) -> Result<LuaValue<'a>, LuaError> {
        let flags = if is_list { RV_TABLE_LIST } else { 0 };
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `out` is writable.
        let status =
            unsafe { (self.lua.new_table)(self.cx, list_hint, field_hint, flags, &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Marks `table` as a list with `json.array(t)`'s rules.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `table` is not a table or already has
    /// another metatable.
    pub fn mark_list(&self, table: LuaValue<'a>) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is active.
        let status = unsafe { (self.lua.mark_list)(self.cx, table.raw()) };
        self.check(status)
    }

    /// Returns whether `value` is a table marked as a list.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the call fails.
    pub fn is_list(&self, value: LuaValue<'a>) -> Result<bool, LuaError> {
        let mut out = 0_u32;
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.is_list)(self.cx, value.raw(), &raw mut out) };
        self.check(status)?;
        Ok(out != 0)
    }

    /// Reads `object[key]`, running `__index` as Lua does.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `object` cannot be indexed or `__index`
    /// raises.
    pub fn get(&self, object: LuaValue<'a>, key: LuaValue<'a>) -> Result<LuaValue<'a>, LuaError> {
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.get)(self.cx, object.raw(), key.raw(), &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Reads `object[name]`, running `__index` as Lua does.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `object` cannot be indexed or `__index`
    /// raises.
    pub fn get_field(&self, object: LuaValue<'a>, name: &str) -> Result<LuaValue<'a>, LuaError> {
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `name` outlives `get_field`.
        let status =
            unsafe { (self.lua.get_field)(self.cx, object.raw(), rv_str(name), &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Reads `table[key]` without metamethods.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `table` is not a table.
    pub fn raw_get(
        &self,
        table: LuaValue<'a>,
        key: LuaValue<'a>,
    ) -> Result<LuaValue<'a>, LuaError> {
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.raw_get)(self.cx, table.raw(), key.raw(), &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Sets `object[key] = value`, running `__newindex` as Lua does.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the assignment is refused or raises.
    pub fn set(
        &self,
        object: LuaValue<'a>,
        key: LuaValue<'a>,
        value: LuaValue<'a>,
    ) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is active.
        let status = unsafe { (self.lua.set)(self.cx, object.raw(), key.raw(), value.raw()) };
        self.check(status)
    }

    /// Sets `object[name] = value`, running `__newindex` as Lua does.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the assignment is refused or raises.
    pub fn set_field(
        &self,
        object: LuaValue<'a>,
        name: &str,
        value: LuaValue<'a>,
    ) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is active and `name` outlives `set_field`.
        let status =
            unsafe { (self.lua.set_field)(self.cx, object.raw(), rv_str(name), value.raw()) };
        self.check(status)
    }

    /// Returns `table`'s raw border length without running `__len`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `table` is not a table.
    pub fn raw_len(&self, table: LuaValue<'a>) -> Result<i64, LuaError> {
        let mut out = 0_i64;
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.raw_len)(self.cx, table.raw(), &raw mut out) };
        self.check(status)?;
        Ok(out)
    }

    /// Sets `metatable` (`RV_TABLE` or `RV_NIL`) on `table`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `table`'s metatable is protected or
    /// `metatable` contains `__gc`, `__mode`, or `__close`.
    pub fn set_metatable(
        &self,
        table: LuaValue<'a>,
        metatable: LuaValue<'a>,
    ) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is active.
        let status = unsafe { (self.lua.set_metatable)(self.cx, table.raw(), metatable.raw()) };
        self.check(status)
    }

    /// Compares `a` and `b` without running `__eq`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if either handle is invalid.
    pub fn raw_equal(&self, a: LuaValue<'a>, b: LuaValue<'a>) -> Result<bool, LuaError> {
        let mut out = 0_u32;
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.raw_equal)(self.cx, a.raw(), b.raw(), &raw mut out) };
        self.check(status)?;
        Ok(out != 0)
    }

    /// Starts a deterministic walk of `table`'s keys in the Engine's
    /// `pairs` order.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `table` is not a table or holds an
    /// unorderable key (`table`, `function`, `userdata`, or `thread`).
    pub fn iter_begin(&self, table: LuaValue<'a>) -> Result<RvIter, LuaError> {
        let mut out = RvIter { bits: 0 };
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe { (self.lua.iter_begin)(self.cx, table.raw(), &raw mut out) };
        self.check(status)?;
        Ok(out)
    }

    /// Advances `iter` to the next live `(key, value)` pair, or returns
    /// `Ok(None)` at the end of the walk.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `iter` is invalid.
    pub fn iter_next(
        &self,
        iter: RvIter,
    ) -> Result<Option<(LuaValue<'a>, LuaValue<'a>)>, LuaError> {
        let mut key = LuaValue::nil().raw();
        let mut value = LuaValue::nil().raw();
        let mut done = 0_u32;
        // SAFETY: `self.cx` is active and the out-pointers are writable.
        let status = unsafe {
            (self.lua.iter_next)(self.cx, iter, &raw mut key, &raw mut value, &raw mut done)
        };
        self.check(status)?;
        if done != 0 {
            Ok(None)
        } else {
            Ok(Some((LuaValue::from_raw(key), LuaValue::from_raw(value))))
        }
    }

    /// Creates a Lua function named `name` backed by the closure `f`, which
    /// is dropped when Lua collects the function or the VM closes.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `name` is invalid or the allocation fails.
    pub fn new_function<F>(&self, name: &str, f: F) -> Result<LuaValue<'a>, LuaError>
    where
        F: for<'c> Fn(&LuaPrelude<'c>, &[LuaValue<'c>]) -> Result<Vec<LuaValue<'c>>, LuaError>
            + Send
            + Sync
            + 'static,
    {
        unsafe extern "C" fn trampoline<F>(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus
        where
            F: for<'c> Fn(&LuaPrelude<'c>, &[LuaValue<'c>]) -> Result<Vec<LuaValue<'c>>, LuaError>
                + Send
                + Sync
                + 'static,
        {
            // SAFETY: the Engine passes a valid `cx`, `lua`, `data`, and
            // `args` slice for the duration of this call.
            let prelude = unsafe { LuaPrelude::from_raw(cx, lua) };
            // SAFETY: `data` is the `Box<F>` leaked in `new_function`.
            let closure = unsafe { &*data.cast::<F>() };
            let slice = if nargs == 0 || args.is_null() {
                &[]
            } else {
                // SAFETY: `LuaValue` is `#[repr(transparent)]`-layout-identical
                // to `RvValue` (`PhantomData` is zero-sized).
                unsafe { slice::from_raw_parts(args.cast::<LuaValue<'_>>(), nargs) }
            };
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| closure(&prelude, slice)));
            match outcome {
                Ok(Ok(values)) => {
                    if values.is_empty() {
                        return RV_OK;
                    }
                    prelude.finish(prelude.return_values(&values))
                }
                Ok(Err(err)) => prelude.finish(Err(err)),
                Err(payload) => {
                    let message = format!("Pack function panicked: {}", panic_message(&*payload));
                    contain(move || drop(payload));
                    prelude.finish(Err(LuaError::new(message)))
                }
            }
        }

        unsafe extern "C" fn drop_box<F>(data: *mut c_void) {
            if !data.is_null() {
                // SAFETY: `data` came from `Box::into_raw` below and is
                // freed once by the Engine.
                let boxed = unsafe { Box::from_raw(data.cast::<F>()) };
                contain(move || drop(boxed));
            }
        }

        let info = runvil_plugin_sys::RvFunctionInfo {
            size: size_field::<runvil_plugin_sys::RvFunctionInfo>(),
            reserved: 0,
            name: rv_str(name),
            call: trampoline::<F>,
            drop_fn: Some(drop_box::<F>),
        };
        let data = Box::into_raw(Box::new(f)).cast::<c_void>();
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active, `info` is live for the call, and
        // ownership of `data` transfers to `new_function` on every path.
        let status =
            unsafe { (self.lua.new_function)(self.cx, &raw const info, data, &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Calls `callee` with `args` and returns `nresults` results.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `callee` raises, yields, or `args` /
    /// `nresults` exceeds [`RV_MAX_VALUES`].
    pub fn call(
        &self,
        callee: LuaValue<'a>,
        args: &[LuaValue<'a>],
        nresults: usize,
    ) -> Result<Vec<LuaValue<'a>>, LuaError> {
        if args.len() > RV_MAX_VALUES || nresults > RV_MAX_VALUES {
            return Err(LuaError::from_status(
                RV_ERR_MISUSE,
                "more than 255 values passed or requested",
            ));
        }
        let mut results = vec![LuaValue::nil().raw(); nresults];
        let args_ptr = if args.is_empty() {
            ptr::null()
        } else {
            args.as_ptr().cast::<RvValue>()
        };
        let results_ptr = if nresults == 0 {
            ptr::null_mut()
        } else {
            results.as_mut_ptr()
        };
        // SAFETY: `self.cx` is active and both slices are valid for the
        // call.
        let status = unsafe {
            (self.lua.call)(
                self.cx,
                callee.raw(),
                args_ptr,
                args.len(),
                results_ptr,
                nresults,
            )
        };
        self.check(status)?;
        Ok(results.into_iter().map(LuaValue::from_raw).collect())
    }

    /// Sets the return values of the current Pack function call.
    ///
    /// # Errors
    /// Returns [`LuaError`] if called inside `open` or with more than
    /// [`RV_MAX_VALUES`] values.
    pub fn return_values(&self, values: &[LuaValue<'a>]) -> Result<(), LuaError> {
        let ptr = if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr().cast::<RvValue>()
        };
        // SAFETY: `self.cx` is active and `values` is valid for the call.
        let status = unsafe { (self.lua.return_values)(self.cx, ptr, values.len()) };
        self.check(status)
    }

    /// Creates a new userdata instance of `ty` owning `value` (allocated on
    /// the heap and freed by `ty->drop_fn`).
    ///
    /// # Safety
    /// `ty` must point to a static [`RvUserdataType`] whose `drop_fn`
    /// frees a `Box<T>` (or is `Some(drop_userdata::<T>)`) and whose
    /// callbacks expect `data` to be `*mut T`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if the allocation fails.
    pub unsafe fn new_userdata<T: Send + 'static>(
        &self,
        ty: &'static RvUserdataType,
        value: T,
    ) -> Result<LuaValue<'a>, LuaError> {
        let data = Box::into_raw(Box::new(value)).cast::<c_void>();
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active, `ty` is `'static`, and ownership of
        // `data` passes to the Engine on every path.
        let status =
            unsafe { (self.lua.new_userdata)(self.cx, ptr::from_ref(ty), data, &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Borrows the `T` inside a userdata `value` of type `ty`.
    ///
    /// # Safety
    /// `ty` must be the exact [`RvUserdataType`] used to create `T`
    /// instances with [`new_userdata`](Self::new_userdata), and no mutable
    /// reference to the same instance may be live at the same time.
    ///
    /// # Errors
    /// Returns [`LuaError`] (`RV_ERR_TYPE`) if `value` is not an instance
    /// of `ty`.
    pub unsafe fn userdata_ref<T: 'static>(
        &self,
        value: LuaValue<'a>,
        ty: &'static RvUserdataType,
    ) -> Result<&'a T, LuaError> {
        let mut ptr: *mut c_void = ptr::null_mut();
        // SAFETY: `self.cx` is active and `ptr` is writable.
        let status = unsafe {
            (self.lua.userdata_data)(self.cx, value.raw(), ptr::from_ref(ty), &raw mut ptr)
        };
        self.check(status)?;
        if ptr.is_null() {
            return Err(LuaError::from_status(
                RV_ERR_TYPE,
                "userdata pointer is NULL",
            ));
        }
        // SAFETY: the caller guarantees `ty` holds a boxed `T` valid for `'a`.
        Ok(unsafe { &*ptr.cast::<T>() })
    }

    /// Reads user-value slot `index` on a userdata `value` of type `ty`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `value` is not an instance of `ty` or
    /// `index >= ty.user_values`.
    pub fn user_value(
        &self,
        value: LuaValue<'a>,
        ty: &'static RvUserdataType,
        index: u32,
    ) -> Result<LuaValue<'a>, LuaError> {
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `out` is writable.
        let status = unsafe {
            (self.lua.get_user_value)(self.cx, value.raw(), ptr::from_ref(ty), index, &raw mut out)
        };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Sets user-value slot `index` on a userdata `value` of type `ty` to
    /// `item`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `value` is not an instance of `ty` or
    /// `index >= ty.user_values`.
    pub fn set_user_value(
        &self,
        value: LuaValue<'a>,
        ty: &'static RvUserdataType,
        index: u32,
        item: LuaValue<'a>,
    ) -> Result<(), LuaError> {
        // SAFETY: `self.cx` is active.
        let status = unsafe {
            (self.lua.set_user_value)(self.cx, value.raw(), ptr::from_ref(ty), index, item.raw())
        };
        self.check(status)
    }

    /// Parses `json` into a Lua value using the Engine's `json.decode`
    /// rules, prefixing any error with `who`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `json` is invalid or exceeds the Engine's
    /// limits.
    pub fn from_json(&self, who: &str, json: &str) -> Result<LuaValue<'a>, LuaError> {
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `who`/`json` outlive `from_json`.
        let status =
            unsafe { (self.lua.from_json)(self.cx, rv_str(who), rv_str(json), &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }

    /// Encodes `value` as a JSON Lua string using the Engine's
    /// `json.encode` rules (reading through Engine views), prefixing any
    /// error with `who`.
    ///
    /// # Errors
    /// Returns [`LuaError`] if `value` cannot be encoded as JSON.
    pub fn to_json(&self, who: &str, value: LuaValue<'a>) -> Result<LuaValue<'a>, LuaError> {
        let mut out = LuaValue::nil().raw();
        // SAFETY: `self.cx` is active and `who` outlives `to_json`.
        let status = unsafe { (self.lua.to_json)(self.cx, rv_str(who), value.raw(), &raw mut out) };
        self.check(status)?;
        Ok(LuaValue::from_raw(out))
    }
}

/// Drops a `Box<T>` userdata payload allocated by
/// [`LuaPrelude::new_userdata`], catching any panic in `T`'s `Drop`.
///
/// # Safety
/// `data` must be NULL or a pointer returned by `Box::into_raw(Box::<T>::new(...))`,
/// called at most once.
pub unsafe extern "C" fn drop_userdata<T>(data: *mut c_void) {
    if !data.is_null() {
        // SAFETY: the caller guarantees `data` came from `Box::into_raw`
        // for `T` and is freed once.
        let boxed = unsafe { Box::from_raw(data.cast::<T>()) };
        contain(move || drop(boxed));
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use super::{LuaError, LuaKind, LuaValue};
    use runvil_plugin_sys::{RV_ERR_FATAL, RV_ERR_LUA};

    #[test]
    fn scalar_values_round_trip_their_kinds_and_payloads() {
        assert!(LuaValue::nil().is_nil());
        assert_eq!(LuaValue::nil().kind(), LuaKind::Nil);
        assert!(LuaValue::null().is_null());
        assert_eq!(LuaValue::null().kind(), LuaKind::Null);
        assert_eq!(LuaValue::boolean(true).as_boolean(), Some(true));
        assert_eq!(LuaValue::boolean(false).as_boolean(), Some(false));
        assert_eq!(LuaValue::integer(-42).as_integer(), Some(-42));
        assert_eq!(LuaValue::number(3.25).as_number(), Some(3.25));
        let anchor = 7_u32;
        let ptr = (&raw const anchor).cast_mut().cast::<c_void>();
        assert_eq!(LuaValue::light_userdata(ptr).as_light_userdata(), Some(ptr));
        assert_eq!(LuaKind::Integer.type_name(), "integer");
        assert_eq!(LuaKind::LightUserData.type_name(), "lightuserdata");
    }

    #[test]
    fn lua_error_tracks_its_status_and_fatal_flag() {
        let err = LuaError::new("bad input");
        assert_eq!(err.status(), RV_ERR_LUA);
        assert!(!err.is_fatal());
        assert_eq!(err.to_string(), "bad input");
        let fatal = LuaError::from_status(RV_ERR_FATAL, "out of memory");
        assert!(fatal.is_fatal());
    }
}
