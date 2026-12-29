//! A raw Plugin for the fake Host's own tests: an entry point that
//! follows the contract except for the one [`Breach`] its script names.
//! It ignores what the Host's functions answer and returns `RV_OK`, as a
//! careless Plugin would, so each test sees what the fake Host recorded.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr;

use runvil_plugin_sys::{
    RV_ERR_UNSUPPORTED, RV_OK, RV_PACK_DELETE, RV_PACK_NEW, RV_PENDING, RV_PLUGIN_LOAD,
    RV_PLUGIN_UNLOAD, RV_RESULT_UNTRUSTED, RV_TOOL_CALL, RV_TOOL_CANCEL, RvCall, RvLoadArgs,
    RvPackInfo, RvPackNewArgs, RvPluginInfo, RvStatus, RvStr, RvToolCallArgs, RvToolInfo,
    RvToolResult, RvWaker,
};
use serde_json::json;

use super::{Failure, Loaded, load_entry};
use crate::ToolInfo;
use crate::entry::{rv_str, size_field};

thread_local! {
    /// The breach the fixture on this thread makes.
    static SCRIPT: Cell<Breach> = const { Cell::new(Breach::None) };
    /// How many `RV_PACK_DELETE` calls the fixture on this thread got.
    pub(super) static DELETES: Cell<usize> = const { Cell::new(0) };
    /// How many `RV_TOOL_CANCEL` calls the fixture on this thread got.
    pub(super) static CANCELS: Cell<usize> = const { Cell::new(0) };
    /// How many steps the fixture on this thread got with an answer.
    pub(super) static ANSWERS: Cell<usize> = const { Cell::new(0) };
    /// The waker of the last step the fixture on this thread got, until
    /// the fixture is unloaded. A test wakes a call through it.
    pub(super) static WAKER: Cell<Option<RvWaker>> = const { Cell::new(None) };
    /// What each step the fixture on this thread got was lent: the
    /// resources, and the address of the waker's `ctx`.
    pub(super) static LENT: RefCell<Vec<(String, usize)>> = const { RefCell::new(Vec::new()) };
    /// The caller, section, entry, and model each step the fixture on
    /// this thread got was lent.
    pub(super) static ORIGIN: RefCell<Vec<(u32, String, String, String)>> =
        const { RefCell::new(Vec::new()) };
}

/// The one rule the fixture breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Breach {
    /// Follows the contract.
    None,
    /// Describes itself through a `ctx` that is not its load's.
    LoadCtx,
    /// Calls `describe_plugin` twice.
    DescribeTwice,
    /// Names itself with something other than one segment.
    PluginName,
    /// Gives an empty version.
    NoVersion,
    /// Returns from its load without describing itself.
    Undescribed,
    /// Calls the load's `refuse` twice.
    RefuseLoadTwice,
    /// Inserts a Pack whose name has no vendor.
    PackName,
    /// Inserts one Pack twice.
    PackTwice,
    /// Inserts a Pack whose description has two lines.
    PackDescription,
    /// Inserts a Pack whose info has a nonzero `reserved`.
    PackReserved,
    /// Calls `add_tool` during its load.
    PackFunctionInLoad,
    /// Adds a tool through a `ctx` that is not its call's.
    PackCtx,
    /// Adds a tool whose `RvToolInfo` has a nonzero `reserved`.
    ToolReserved,
    /// Adds a tool whose `json` is not valid `ToolInfo` JSON.
    ToolBadJson,
    /// Adds a tool whose name exceeds 64 bytes.
    ToolNameTooLong,
    /// Adds a tool whose name is not one segment.
    ToolName,
    /// Adds one tool twice.
    ToolTwice,
    /// Adds a tool whose wire name has a `/`.
    WireName,
    /// Adds a tool whose wire name is `Some("")`.
    WireNameEmpty,
    /// Adds a tool whose wire name starts with a digit instead of an ASCII letter.
    WireNameLeadingDigit,
    /// Adds a tool whose wire name exceeds 64 bytes.
    WireNameTooLong,
    /// Adds a tool with an empty description.
    NoDescription,
    /// Adds a tool whose input schema is a JSON array.
    InputSchema,
    /// Adds a tool whose output schema is a JSON array.
    OutputSchema,
    /// Calls `describe_plugin` during `RV_PACK_NEW`.
    LoadFunctionInPackNew,
    /// Declines to make its Pack instance.
    RefusePack,
    /// Answers `RV_PACK_NEW` with `RV_ERR_UNSUPPORTED`.
    PackStatus,
    /// Finishes through a `ctx` that is not its step's.
    FinishCtx,
    /// Calls `finish` twice.
    FinishTwice,
    /// Finishes with a kind the contract does not name.
    Kind,
    /// Returns `RV_OK` from a step without finishing.
    NoFinish,
    /// Answers `RV_TOOL_CALL` with `RV_ERR_UNSUPPORTED`.
    CallStatus,
    /// Finishes and then returns `RV_PENDING`.
    FinishThenPending,
    /// Hands `finish` a NULL result and returns `RV_PENDING`.
    MisuseThenPending,
    /// Makes two file requests in one step and returns `RV_PENDING`.
    RequestTwice,
    /// Makes a file request, then finishes in the same step.
    RequestThenFinish,
    /// Finishes, then makes a file request in the same step.
    FinishThenRequest,
}

/// Loads the fixture on this thread with `breach` as its script.
pub(super) fn load(breach: Breach) -> Result<Loaded, Failure> {
    SCRIPT.set(breach);
    // SAFETY: `entry` follows the contract apart from the breach, which
    // the fake Host answers without reading anything invalid, and never
    // unwinds.
    unsafe { load_entry(entry) }
}

/// The fixture's entry point.
///
/// # Safety
/// `call` must come from the fake Host and follow the contract.
pub(super) unsafe extern "C" fn entry(call: *mut RvCall) -> RvStatus {
    let breach = SCRIPT.get();
    // SAFETY: the fake Host made `call`, with the arguments struct of its
    // verb behind `args`.
    unsafe {
        match (*call).verb {
            RV_PLUGIN_LOAD => load_verb(call, &*(*call).args.cast(), breach),
            RV_PLUGIN_UNLOAD => {
                // No waker is valid once the unload returns.
                WAKER.set(None);
                RV_OK
            }
            RV_PACK_NEW => pack_new(call, &*(*call).args.cast(), breach),
            RV_PACK_DELETE => count(&DELETES),
            RV_TOOL_CALL => tool_call(call, &*(*call).args.cast(), breach),
            RV_TOOL_CANCEL => {
                // A Plugin may wake a call while it frees the call's
                // state, as a destructor does.
                wake_kept();
                count(&CANCELS)
            }
            _ => RV_OK,
        }
    }
}

/// Wakes through the waker of the last step the fixture on this thread
/// got, when it got one.
pub(super) fn wake_kept() {
    if let Some(waker) = WAKER.get() {
        // SAFETY: the fake Host keeps every waker valid until the fixture
        // is unloaded, which forgets this one.
        unsafe { (waker.wake)(waker.ctx) };
    }
}

/// Adds one to `counter` and answers `RV_OK`.
fn count(counter: &'static std::thread::LocalKey<Cell<usize>>) -> RvStatus {
    counter.set(counter.get() + 1);
    RV_OK
}

/// A pointer that is not NULL, for an instance nothing ever reads.
fn dangling() -> *mut c_void {
    ptr::NonNull::<u8>::dangling().as_ptr().cast()
}

/// `ctx`, or NULL when the fixture breaks `wrong`.
fn ctx_unless(breach: Breach, wrong: Breach, ctx: *mut c_void) -> *mut c_void {
    if breach == wrong {
        ptr::null_mut()
    } else {
        ctx
    }
}

/// `plain`, or `broken` when the fixture breaks `wrong`.
fn text_unless(breach: Breach, wrong: Breach, plain: &'static str, broken: &'static str) -> RvStr {
    rv_str(if breach == wrong { broken } else { plain })
}

/// The fixture's description of itself.
fn plugin_info(breach: Breach) -> RvPluginInfo {
    RvPluginInfo {
        size: size_field::<RvPluginInfo>(),
        reserved: 0,
        name: text_unless(breach, Breach::PluginName, "fixture", "Not A Segment"),
        version: text_unless(breach, Breach::NoVersion, "1", ""),
    }
}

/// Answers `RV_PLUGIN_LOAD`.
///
/// # Safety
/// `call` and `args` are the fake Host's open load.
unsafe fn load_verb(call: *mut RvCall, args: &RvLoadArgs, breach: Breach) -> RvStatus {
    let info = plugin_info(breach);
    let ctx = ctx_unless(breach, Breach::LoadCtx, args.ctx);
    // SAFETY: the open load's own functions, and structs that outlive each
    // call.
    unsafe {
        match breach {
            Breach::Undescribed => {}
            Breach::RefuseLoadTwice => {
                (args.refuse)(args.ctx, rv_str("first"));
                return (args.refuse)(args.ctx, rv_str("second"));
            }
            Breach::DescribeTwice => {
                (args.describe_plugin)(ctx, &raw const info);
                (args.describe_plugin)(ctx, &raw const info);
            }
            _ => {
                (args.describe_plugin)(ctx, &raw const info);
            }
        }
        let pack = RvPackInfo {
            size: size_field::<RvPackInfo>(),
            reserved: u32::from(breach == Breach::PackReserved),
            name: text_unless(breach, Breach::PackName, "acme/fixture", "fixture"),
            description: text_unless(
                breach,
                Breach::PackDescription,
                "A fixture Pack",
                "two\nlines",
            ),
            lua_prelude: RvStr {
                ptr: ptr::null(),
                len: 0,
            },
        };
        (args.insert_pack)(args.ctx, &raw const pack);
        if breach == Breach::PackTwice {
            (args.insert_pack)(args.ctx, &raw const pack);
        }
        if breach == Breach::PackFunctionInLoad {
            let json = first_tool_json(breach);
            let tool = rv_tool(&json, false);
            super::pack::add_tool(args.ctx, &raw const tool);
        }
        (*call).plugin = dangling();
    }
    RV_OK
}

/// Builds an [`RvToolInfo`] borrowing `json`.
fn rv_tool(json: &str, bad_reserved: bool) -> RvToolInfo {
    RvToolInfo {
        size: size_field::<RvToolInfo>(),
        reserved: u32::from(bad_reserved),
        json: rv_str(json),
    }
}

/// The JSON string for the fixture's first tool under `breach`.
fn first_tool_json(breach: Breach) -> String {
    if breach == Breach::ToolBadJson {
        return "{not json".to_owned();
    }
    let name = match breach {
        Breach::ToolNameTooLong => "a".repeat(65),
        Breach::ToolName => "Not A Segment".to_owned(),
        _ => "tool".to_owned(),
    };
    let description = if breach == Breach::NoDescription {
        ""
    } else {
        "A fixture tool."
    };
    let input_schema = if breach == Breach::InputSchema {
        json!([])
    } else {
        json!({})
    };
    let wire_name = match breach {
        Breach::WireName => "web/fetch".to_owned(),
        Breach::WireNameEmpty => String::new(),
        Breach::WireNameLeadingDigit => "0_fetch".to_owned(),
        Breach::WireNameTooLong => "a".repeat(65),
        _ => "Tool".to_owned(),
    };
    let mut tool = ToolInfo::new(name, description, input_schema).with_wire_name(wire_name);
    if breach == Breach::OutputSchema {
        tool = tool.with_output_schema(json!([]));
    }
    serde_json::to_string(&tool).unwrap()
}

/// Answers `RV_PACK_NEW`.
///
/// # Safety
/// `call` and `args` are the fake Host's open call.
unsafe fn pack_new(call: *mut RvCall, args: &RvPackNewArgs, breach: Breach) -> RvStatus {
    let ctx = ctx_unless(breach, Breach::PackCtx, args.ctx);
    let first_json = first_tool_json(breach);
    let other_json = serde_json::to_string(
        &ToolInfo::new("other", "Another fixture tool.", json!({})).with_changes_files(true),
    )
    .unwrap();
    let asks_json = serde_json::to_string(&ToolInfo::new(
        "asks",
        "A fixture tool that reads a file.",
        json!({}),
    ))
    .unwrap();
    let parks_json = serde_json::to_string(&ToolInfo::new(
        "parks",
        "A fixture tool that wakes nothing.",
        json!({}),
    ))
    .unwrap();
    let first = rv_tool(&first_json, breach == Breach::ToolReserved);
    let other = rv_tool(&other_json, false);
    let asks = rv_tool(&asks_json, false);
    let parks = rv_tool(&parks_json, false);
    // SAFETY: the open call's own functions, and structs and JSON strings
    // that outlive each call.
    unsafe {
        match breach {
            Breach::RefusePack => return (args.refuse)(args.ctx, rv_str("no instance today")),
            Breach::PackStatus => return RV_ERR_UNSUPPORTED,
            Breach::LoadFunctionInPackNew => {
                let info = plugin_info(breach);
                super::load::describe_plugin(args.ctx, &raw const info);
            }
            _ => {}
        }
        (args.add_tool)(ctx, &raw const first);
        if breach == Breach::ToolTwice {
            (args.add_tool)(ctx, &raw const first);
        }
        (args.add_tool)(ctx, &raw const other);
        (args.add_tool)(ctx, &raw const asks);
        (args.add_tool)(ctx, &raw const parks);
        (*call).pack_run = dangling();
    }
    RV_OK
}

/// Answers `RV_TOOL_CALL`, keeps the step's waker in [`WAKER`], and notes
/// in [`LENT`] what the step was lent.
///
/// The tool `other` returns `RV_PENDING` twice before it finishes,
/// counting its steps in `call->tool_call`, and wakes its call before
/// each `RV_PENDING`, because no file request brings its next step. The
/// tool `parks` does the same and wakes nothing, so its call is due a
/// next step only once a test has woken it. The tool `asks` reads the
/// file its arguments name, in two steps. The tool `tool` finishes at
/// once, with the kind its arguments spell, and its name and arguments
/// as the text.
///
/// # Safety
/// `call` and `args` are the fake Host's open step.
unsafe fn tool_call(call: *mut RvCall, args: &RvToolCallArgs, breach: Breach) -> RvStatus {
    // SAFETY: the Host keeps both strings valid for the step, and the fake
    // Host only ever sends UTF-8.
    let (tool, arguments) = unsafe { (text(args.tool), text(args.arguments)) };
    WAKER.set(Some(args.waker));
    // SAFETY: the Host keeps the strings valid for the step.
    let (resources, section, entry, model) = unsafe {
        (
            text((*call).resources).to_owned(),
            text(args.section).to_owned(),
            text(args.entry).to_owned(),
            text(args.model).to_owned(),
        )
    };
    LENT.with_borrow_mut(|lent| lent.push((resources, args.waker.ctx.addr())));
    ORIGIN.with_borrow_mut(|origin| origin.push((args.caller, section, entry, model)));
    if !args.answer.is_null() {
        ANSWERS.set(ANSWERS.get() + 1);
    }
    if tool == "asks" {
        // SAFETY: `call` and `args` are the fake Host's open step.
        return unsafe { asks(call, args, arguments) };
    }
    let counts = tool == "other" || tool == "parks";
    // SAFETY: `call` is the fake Host's open step.
    let steps = unsafe { (*call).tool_call }.addr();
    if counts && steps < 2 {
        // SAFETY: as above.
        unsafe { (*call).tool_call = ptr::without_provenance_mut(steps + 1) };
        if tool == "other" {
            // SAFETY: the open step's own waker.
            unsafe { (args.waker.wake)(args.waker.ctx) };
        }
        return RV_PENDING;
    }
    let text = if counts {
        format!("{tool} after {steps} steps")
    } else {
        format!("{tool} {arguments}")
    };
    let result = RvToolResult {
        size: size_field::<RvToolResult>(),
        kind: if breach == Breach::Kind {
            9
        } else {
            arguments.parse().unwrap_or(0)
        },
        text: rv_str(&text),
    };
    let ctx = ctx_unless(breach, Breach::FinishCtx, args.ctx);
    // SAFETY: the open step's own function, and a result that outlives
    // each call.
    unsafe {
        match breach {
            Breach::NoFinish => return RV_OK,
            Breach::CallStatus => return RV_ERR_UNSUPPORTED,
            Breach::MisuseThenPending => {
                (args.finish)(args.ctx, ptr::null());
                return RV_PENDING;
            }
            Breach::RequestTwice => {
                (args.file_stat)(args.ctx, rv_str("/a"));
                (args.file_stat)(args.ctx, rv_str("/a"));
                return RV_PENDING;
            }
            Breach::RequestThenFinish => {
                (args.file_stat)(args.ctx, rv_str("/a"));
            }
            _ => {}
        }
        (args.finish)(ctx, &raw const result);
        if breach == Breach::FinishTwice {
            (args.finish)(ctx, &raw const result);
        }
        if breach == Breach::FinishThenRequest {
            (args.file_stat)(args.ctx, rv_str("/a"));
        }
    }
    if breach == Breach::FinishThenPending {
        return RV_PENDING;
    }
    RV_OK
}

/// Answers a step of the tool `asks`. Its first step asks for the whole
/// file `path` names and returns `RV_PENDING`. Its second step finishes
/// with what the answer holds: the file's bytes as text, or the kind and
/// the text of the error.
///
/// # Safety
/// `call` and `args` are the fake Host's open step.
unsafe fn asks(call: *mut RvCall, args: &RvToolCallArgs, path: &str) -> RvStatus {
    // SAFETY: the open step's own functions, a path and a result that
    // outlive each call, and an answer the fake Host keeps valid for the
    // step.
    unsafe {
        if (*call).tool_call.is_null() {
            (args.file_read)(args.ctx, rv_str(path), 0, u64::MAX);
            (*call).tool_call = dangling();
            return RV_PENDING;
        }
        let said = match args.answer.as_ref() {
            None => "no answer".to_owned(),
            Some(answer) if answer.status == RV_OK => text(RvStr {
                ptr: answer.bytes.ptr.cast(),
                len: answer.bytes.len,
            })
            .to_owned(),
            Some(answer) => format!("{}: {}", answer.error.kind, text(answer.error.text)),
        };
        let result = RvToolResult {
            size: size_field::<RvToolResult>(),
            kind: RV_RESULT_UNTRUSTED,
            text: rv_str(&said),
        };
        (args.finish)(args.ctx, &raw const result);
    }
    RV_OK
}

/// The text `s` holds, or the empty string when it is not UTF-8.
///
/// # Safety
/// `s.ptr` is valid for reads of `s.len` bytes for the lifetime `'a`.
unsafe fn text<'a>(s: RvStr) -> &'a str {
    if s.len == 0 {
        return "";
    }
    // SAFETY: the caller guarantees the pointer and the length.
    let bytes = unsafe { std::slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) };
    std::str::from_utf8(bytes).unwrap_or_default()
}
