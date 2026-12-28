//! The call the loader has open on a thread: the [`Session`] its `ctx`
//! points at, the thread-local slot that names it, and the checks every
//! function a Plugin calls back begins with.

use std::cell::Cell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::slice;

use runvil_plugin::VfsOp;
use runvil_plugin_sys::{
    RV_ERR_MISUSE, RV_ERR_REFUSED, RV_HOST_ATTACH, RV_MAX_LINE, RV_PACK_HELP, RV_PACK_NEW,
    RV_PACK_OPEN, RV_PACK_RENDER, RV_PLUGIN_LOAD, RV_RUN_BEGIN, RvStatus, RvStr, RvVerb,
};
use runvil_types::{Error, ToolDescriptor, ToolOutput};

#[cfg(test)]
#[path = "session-tests.rs"]
mod tests;

thread_local! {
    /// The session of the call open on this thread, which its `ctx` points
    /// at, or `None` while no call is open. A `Cell`, so no borrow is ever
    /// held and no borrow check can fail: `answer` takes it out while it
    /// works, and `open` and `closed` swap it.
    static OPEN: Cell<Option<NonNull<Session>>> = const { Cell::new(None) };
}

/// What one call into a Plugin has reported so far; the call's `ctx`
/// points at it.
pub(crate) struct Session {
    /// The call's verb.
    verb: RvVerb,
    /// The first way the Plugin broke the contract during the call.
    pub(crate) misuse: Option<&'static str>,
    /// The reason the Plugin declined with.
    pub(crate) refusal: Option<String>,
    /// The name and version a load described the Plugin with.
    pub(crate) described: Option<(String, String)>,
    /// The Packs `(name, description, lua_prelude)` a load inserted, in
    /// order.
    pub(crate) packs: Vec<(String, String, String)>,
    /// The tools a Pack creation, render or help query added, in order.
    pub(crate) tools: Vec<ToolDescriptor>,
    pub(crate) catalog_bytes: usize,
    /// The Markdown help text an `RV_PACK_HELP` call supplied.
    pub(crate) help: Option<String>,
    /// The result a step finished its call with.
    pub(crate) result: Option<Result<ToolOutput, Error>>,
    /// The file request a step made: the one operation a file function
    /// of the step asked for.
    pub(crate) request: Option<VfsOp>,
    pub(crate) permission: Option<runvil_plugin::PermissionRequest>,
    pub(crate) output: String,
    pub(crate) review_enabled: bool,
    pub(crate) output_enabled: bool,
}

impl Session {
    pub(crate) const fn new(verb: RvVerb) -> Session {
        Session {
            verb,
            misuse: None,
            refusal: None,
            described: None,
            packs: Vec::new(),
            tools: Vec::new(),
            catalog_bytes: 0,
            help: None,
            result: None,
            request: None,
            permission: None,
            output: String::new(),
            review_enabled: false,
            output_enabled: false,
        }
    }
}

/// Sends one call with `session` open on this thread. `send` gets the
/// session's `ctx` and returns the Plugin's status. The session is closed
/// before this returns.
pub(crate) fn open_in(
    session: &mut Session,
    send: impl FnOnce(*mut c_void) -> RvStatus,
) -> RvStatus {
    let ptr = NonNull::from(session);
    // A call inside a call, on one thread, keeps the outer session.
    let outer = OPEN.with(|cell| cell.replace(Some(ptr)));
    let status = send(ptr.as_ptr().cast());
    // Everything that touches the slot while `send` runs (`answer`, `open`,
    // and `closed`) puts back what it replaced, so this swap closes the
    // session opened above.
    OPEN.with(|cell| cell.set(outer));
    status
}

/// Sends one call of `verb` with a stack-allocated session open on this
/// thread, and returns the Plugin's status and what the Plugin reported.
pub(crate) fn open(
    verb: RvVerb,
    send: impl FnOnce(*mut c_void) -> RvStatus,
) -> (RvStatus, Session) {
    let mut session = Session::new(verb);
    let status = open_in(&mut session, send);
    (status, session)
}

/// Sends a call that has no arguments, with no session open on this
/// thread, so a function the Plugin calls meanwhile answers
/// RV_ERR_MISUSE.
pub(crate) fn closed(send: impl FnOnce() -> RvStatus) -> RvStatus {
    // A call inside a call, on one thread, must not see the outer session.
    // The last `Arc` of a Plugin may drop inside a thread-local destructor;
    // `try_with` keeps such a call going out even on a thread whose slot is
    // gone, which `answer` treats as no open call.
    let outer = OPEN.try_with(Cell::take).unwrap_or_default();
    let status = send();
    let _restored = OPEN.try_with(|cell| cell.set(outer));
    status
}

/// Answers a callback for `verb`. `f` runs on the session only when this
/// thread has a call of `verb` open and `ctx` is its `ctx`; otherwise the
/// answer is RV_ERR_MISUSE. A fault `f` returns is answered the same way,
/// and an open call records the first misuse. Nothing here reads through
/// `ctx` itself, so a stale, freed, or made-up `ctx` is only compared.
///
/// The session is out of its slot while `f` runs, so a function that `f`
/// somehow reached would find no open call and answer RV_ERR_MISUSE.
pub(crate) fn answer(
    ctx: *mut c_void,
    verb: RvVerb,
    f: impl FnOnce(&mut Session) -> Result<RvStatus, &'static str>,
) -> RvStatus {
    let (wrong_ctx, wrong_call) = match verb {
        RV_PLUGIN_LOAD => (
            "a load function was handed a ctx other than the open RV_PLUGIN_LOAD call's",
            "a load function was called outside RV_PLUGIN_LOAD",
        ),
        RV_HOST_ATTACH => (
            "an attach function was handed a ctx other than the open RV_HOST_ATTACH call's",
            "an attach function was called outside RV_HOST_ATTACH",
        ),
        RV_RUN_BEGIN => (
            "a run function was handed a ctx other than the open RV_RUN_BEGIN call's",
            "a run function was called outside RV_RUN_BEGIN",
        ),
        runvil_plugin_sys::RV_PACK_PREPARE => (
            "a preparation function was handed a ctx other than the open RV_PACK_PREPARE call's",
            "a preparation function was called outside RV_PACK_PREPARE",
        ),
        RV_PACK_NEW => (
            "a Pack function was handed a ctx other than the open RV_PACK_NEW call's",
            "a Pack function was called outside RV_PACK_NEW",
        ),
        RV_PACK_RENDER => (
            "a render function was handed a ctx other than the open RV_PACK_RENDER call's",
            "a render function was called outside RV_PACK_RENDER",
        ),
        RV_PACK_OPEN => (
            "an open function was handed a ctx other than the open RV_PACK_OPEN call's",
            "an open function was called outside RV_PACK_OPEN",
        ),
        RV_PACK_HELP => (
            "a help function was handed a ctx other than the open RV_PACK_HELP call's",
            "a help function was called outside RV_PACK_HELP",
        ),
        _ => (
            "a tool call function was handed a ctx other than the open RV_TOOL_CALL step's",
            "a tool call function was called outside RV_TOOL_CALL",
        ),
    };
    OPEN.try_with(|cell| {
        let Some(open) = cell.take() else {
            return RV_ERR_MISUSE;
        };
        // SAFETY: only `open_in` fills the slot, with the live session of the
        // call it has open on this thread, and it empties the slot before
        // that session can be freed. The slot is empty while this runs, so
        // nothing else reaches the session meanwhile.
        let session = unsafe { &mut *open.as_ptr() };
        let outcome = if !ptr::eq(open.as_ptr().cast::<c_void>(), ctx) {
            Err(wrong_ctx)
        } else if session.verb != verb {
            Err(wrong_call)
        } else {
            f(session)
        };
        let status = outcome.unwrap_or_else(|fault| {
            session.misuse.get_or_insert(fault);
            RV_ERR_MISUSE
        });
        cell.set(Some(open));
        status
    })
    .unwrap_or(RV_ERR_MISUSE)
}

/// Records the Plugin's refusal of the open call of `VERB`, validated;
/// returns RV_ERR_REFUSED, or RV_ERR_MISUSE for a `ctx` it doesn't answer
/// or a second refusal.
///
/// # Safety
/// When `reason.ptr` is non-NULL and `reason.len` is nonzero, `reason.ptr`
/// must point to `reason.len` readable bytes for the duration of this call.
pub(crate) unsafe extern "C" fn refuse<const VERB: RvVerb>(
    ctx: *mut c_void,
    reason: RvStr,
) -> RvStatus {
    answer(ctx, VERB, |session| {
        if session.refusal.is_some() {
            return Err("refuse was called twice");
        }
        // SAFETY: the caller guarantees `reason.ptr` is readable for
        // `reason.len` bytes for the duration of this call.
        session.refusal = Some(unsafe { REASON.read(reason) }?);
        Ok(RV_ERR_REFUSED)
    })
}

/// The bound of one string, or of one run of bytes, and what each way of
/// breaking it is called.
pub(crate) struct Field {
    cap: usize,
    too_long: &'static str,
    null_with_length: &'static str,
    not_utf8: &'static str,
}

/// The [`Field`] of the string, or the run of bytes, `$what` names,
/// bounded at `$cap` bytes. The number is a literal, because it is part
/// of the text of a misuse. A third argument is the contract's limit,
/// which the number must equal.
macro_rules! field {
    ($what:literal, $cap:literal $(, $limit:expr)?) => {{
        $(const _: () = assert!($cap == $limit);)?
        $crate::session::Field::new(
            $cap,
            concat!($what, " is longer than ", $cap, " bytes"),
            concat!($what, " has a NULL pointer and a nonzero length"),
            concat!($what, " is not UTF-8"),
        )
    }};
}
pub(crate) use field;

/// A refusal's reason.
const REASON: Field = field!("the refusal reason", 1024, RV_MAX_LINE);

impl Field {
    /// A field bounded at `cap` bytes, with the name of each breach.
    pub(crate) const fn new(
        cap: usize,
        too_long: &'static str,
        null_with_length: &'static str,
        not_utf8: &'static str,
    ) -> Field {
        Field {
            cap,
            too_long,
            null_with_length,
            not_utf8,
        }
    }

    /// Copies the string `s` holds, which must be UTF-8, under the rules
    /// of [`Field::bytes`].
    ///
    /// # Safety
    /// The rule of [`Field::bytes`], for `s.ptr` and `s.len`.
    pub(crate) unsafe fn read(&self, s: RvStr) -> Result<String, &'static str> {
        // SAFETY: the caller's guarantee is that of `Field::bytes`.
        let bytes = unsafe { self.bytes(s.ptr.cast::<u8>(), s.len) }?;
        String::from_utf8(bytes).map_err(|_| self.not_utf8)
    }

    /// Copies the `len` bytes at `ptr`. The length is checked against the
    /// cap before any byte is read, and `ptr` is read only when `len` is
    /// nonzero, because `slice::from_raw_parts` with a NULL pointer is
    /// undefined behavior even at length 0.
    ///
    /// # Safety
    /// When `ptr` is not NULL and `len` is from 1 to the cap, `ptr` must
    /// be valid for reads of `len` bytes for the duration of this call.
    /// No other `ptr` is read.
    pub(crate) unsafe fn bytes(&self, ptr: *const u8, len: usize) -> Result<Vec<u8>, &'static str> {
        if len > self.cap {
            return Err(self.too_long);
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        if ptr.is_null() {
            return Err(self.null_with_length);
        }
        // SAFETY: `ptr` is not NULL and `len` is at most the cap, and the
        // caller guarantees `ptr` is valid for `len` bytes.
        Ok(unsafe { slice::from_raw_parts(ptr, len) }.to_vec())
    }
}

/// One struct a Plugin hands a function, and what each way of handing it
/// over wrongly is called.
pub(crate) struct Shape {
    null: &'static str,
    misaligned: &'static str,
    short: &'static str,
}

/// The [`Shape`] of the struct `$struct`, which the function `$function`
/// takes and calls its `$what`.
macro_rules! shape {
    ($function:literal, $what:literal, $struct:literal) => {
        $crate::session::Shape::new(
            concat!($function, " was handed a NULL ", $what),
            concat!($function, " was handed a misaligned ", $what),
            concat!("the ", $what, "'s size is shorter than ", $struct),
        )
    };
}
pub(crate) use shape;

/// What a `reserved` field that holds anything but zero is called.
pub(crate) const RESERVED: &str = "the info's reserved field is not zero";

impl Shape {
    /// A shape with the name of each breach.
    pub(crate) const fn new(
        null: &'static str,
        misaligned: &'static str,
        short: &'static str,
    ) -> Shape {
        Shape {
            null,
            misaligned,
            short,
        }
    }

    /// The struct `at` points at, once it is known to be whole.
    ///
    /// # Safety
    /// When `at` is not NULL and is aligned, it must be readable as a
    /// struct that begins with a `u32` saying how much of it the Plugin
    /// wrote, and readable as a whole `T` when that says so, for the
    /// lifetime `'a`.
    pub(crate) unsafe fn read<'a, T>(&self, at: *const T) -> Result<&'a T, &'static str> {
        if at.is_null() {
            return Err(self.null);
        }
        if !at.is_aligned() {
            return Err(self.misaligned);
        }
        // SAFETY: `at` is not NULL and is aligned, and `size` is the first
        // field of a struct the Plugin wrote, so it is readable on its own.
        let size = unsafe { at.cast::<u32>().read() };
        if (size as usize) < size_of::<T>() {
            return Err(self.short);
        }
        // SAFETY: `size` says the Plugin wrote a whole `T`.
        Ok(unsafe { &*at })
    }
}

/// `size_of::<T>()` as the `u32` a contract struct's `size` field holds.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the assertion bounds the size to a u32"
)]
pub(crate) const fn size_field<T>() -> u32 {
    assert!(
        size_of::<T>() <= u32::MAX as usize,
        "a contract struct's size fits its u32 size field"
    );
    size_of::<T>() as u32
}

/// `s` as the contract's pointer and length.
pub(crate) const fn rv_str(s: &str) -> RvStr {
    RvStr {
        ptr: s.as_ptr().cast(),
        len: s.len(),
    }
}
