//! `RV_PACK_NEW`, `RV_PACK_RENDER`, and `RV_PACK_DELETE`: making one run's
//! instance of a Pack and adding its tools, listing the tools a model is
//! shown, and dropping the instance.

use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{self, AssertUnwindSafe};
use std::slice;

use runvil_plugin_sys::{
    RV_ERR_MISUSE, RV_ERR_UNSUPPORTED, RV_OK, RV_TABLE, RvCall, RvLua, RvPackHelpArgs,
    RvPackNewArgs, RvPackOpenArgs, RvPackRenderArgs, RvStatus, RvToolInfo,
};

use super::{args, contain, panic_message, read_str, refuse, rv_str, size_field};
use crate::lua::{LuaPrelude, LuaValue};
use crate::pack::PackRun;
use crate::{Pack, Plugin, Refusal, RenderContext, ToolInfo};

/// Answers `RV_PACK_NEW`: makes the instance on the run or loaded Plugin,
/// adds each of its tools, and only then hands the instance to the Host.
/// A refusal, or a panic while the instance is made or lists its tools,
/// declines through the Host's `refuse`, and every path that fails frees
/// what it made.
///
/// # Safety
/// `call` points to a whole `RvCall` whose `plugin` is NULL or the
/// pointer `load::<P>` set. Its scope handles are the live outputs of
/// attach and begin. Its `args` is NULL or a valid `RvPackNewArgs`.
pub(super) unsafe fn new<P: Plugin>(call: *mut RvCall) -> RvStatus {
    // SAFETY: the caller makes `call` point to a whole `RvCall`.
    let request = unsafe { &*call };
    let plugin = request.plugin.cast::<P>();
    if plugin.is_null() || request.plugin_host.is_null() != request.plugin_run.is_null() {
        return RV_ERR_MISUSE;
    }
    // SAFETY: for this verb `args` is NULL or an `RvPackNewArgs`.
    let args = match unsafe { args::<RvPackNewArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    // SAFETY: the Host keeps the Pack's name valid for the call.
    let Some(name) = (unsafe { read_str(args.pack) }) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: a non-NULL `plugin` is the instance a successful load set,
    // which the Host unloads only after this call returns.
    let plugin = unsafe { &*plugin };
    // SAFETY: a stateful attachment always supplies its live run holder.
    let run = unsafe { request.plugin_run.cast::<super::scope::Run>().as_ref() };
    // SAFETY: the Host lends the input through creation.
    let Some(request_kind) = (unsafe { read_str(args.preparation) }) else {
        return RV_ERR_MISUSE;
    };
    if args.reserved != 0 || request_kind.len() > 16 * 1024 * 1024 {
        return RV_ERR_MISUSE;
    }
    let Ok(request_kind) = serde_json::from_str::<crate::Preparation>(request_kind) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: the Host lends `call->resources` for this call.
    let resources = match unsafe { super::read_resources(call) } {
        Ok(resources) => resources,
        Err(status) => return status,
    };
    let effective = if matches!(request_kind, crate::Preparation::Restore { .. }) {
        "{}"
    } else {
        resources
    };
    let made = panic::catch_unwind(AssertUnwindSafe(|| {
        let pack = match run {
            Some(run) => run.0.new_pack(name, effective)?,
            None => plugin.new_pack(name, effective)?,
        };
        let pending = pack.prepare(request_kind, effective);
        let tools = if pending.is_none() {
            pack.tools()
        } else {
            Vec::new()
        };
        Ok((pack, tools, pending))
    }));
    let (pack, tools, pending) = match made {
        Ok(Ok(made)) => made,
        // SAFETY: `args` belongs to the open call.
        Ok(Err(refusal)) => return unsafe { refuse(args.refuse, args.ctx, &refusal) },
        Err(payload) => {
            let refusal = Refusal::new(format!(
                "the Pack panicked while it was made: {}",
                panic_message(&*payload)
            ));
            contain(move || drop(payload));
            // SAFETY: as above.
            return unsafe { refuse(args.refuse, args.ctx, &refusal) };
        }
    };
    // SAFETY: `args` belongs to the open call, and this is its thread.
    let status = unsafe { add_tools(args.add_tool, args.ctx, &tools) };
    if status != RV_OK {
        contain(move || drop(pack));
        return status;
    }
    let waiting = pending.is_some();
    let pack_run = Box::new(PackRun { pack, pending });
    // SAFETY: the caller makes `call` point to a whole `RvCall`, which
    // nothing else reads or writes while this call runs.
    unsafe { (&raw mut (*call).pack_run).write(Box::into_raw(pack_run).cast()) };
    if waiting {
        runvil_plugin_sys::RV_PENDING
    } else {
        RV_OK
    }
}

/// # Safety
/// The Host exclusively lends the instance until this poll returns, with a
/// valid waker through unload and callbacks through this call only.
pub(super) unsafe fn prepare(call: *mut RvCall) -> RvStatus {
    use std::task::{Context, Poll, Waker};
    // SAFETY: the Host keeps the preparation arguments live for this call.
    let args = match unsafe { args::<RvPackNewArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    if args.reserved != 0 || args.preparation.len != 0 || args.pack.len != 0 {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the instance is live and cannot be called or deleted concurrently.
    let Some(instance) = (unsafe { (*call).pack_run.cast::<PackRun>().as_mut() }) else {
        return RV_ERR_MISUSE;
    };
    let Some(future) = instance.pending.as_mut() else {
        return RV_ERR_MISUSE;
    };
    let waker = Waker::from(std::sync::Arc::new(super::tool::CallWaker(args.waker)));
    let poll = panic::catch_unwind(AssertUnwindSafe(|| {
        let metadata = match future.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Pending => return Ok(None),
            Poll::Ready(value) => value?,
        };
        Ok(Some((instance.pack.tools(), metadata)))
    }));
    let result = match poll {
        Ok(Ok(None)) => return runvil_plugin_sys::RV_PENDING,
        Ok(other) => other,
        Err(payload) => {
            contain(move || drop(payload));
            Err(Refusal::new("the Pack panicked during preparation"))
        }
    };
    let done = instance.pending.take();
    contain(move || drop(done));
    match result {
        // SAFETY: callbacks borrow the preparation context on this thread.
        Err(reason) => unsafe { refuse(args.refuse, args.ctx, &reason) },
        Ok(Some((tools, metadata))) => {
            if !metadata.is_null() {
                let text = metadata.to_string();
                // SAFETY: the JSON and callback context outlive this call.
                let status = unsafe { (args.set_metadata)(args.ctx, rv_str(&text)) };
                if status != RV_OK {
                    return status;
                }
            }
            // SAFETY: tools and context remain live during publication.
            unsafe { add_tools(args.add_tool, args.ctx, &tools) }
        }
        Ok(None) => RV_ERR_MISUSE,
    }
}

/// The function a call's arguments carry for adding one tool.
type AddTool = unsafe extern "C" fn(*mut c_void, *const RvToolInfo) -> RvStatus;

/// Serializes each of `tools` as JSON and passes it through `add_tool`,
/// stopping at the first status that is not `RV_OK`.
///
/// # Safety
/// `add_tool` and `ctx` come from the arguments struct of the
/// `RV_PACK_NEW`, `RV_PACK_HELP` or `RV_PACK_RENDER` call open on this thread.
unsafe fn add_tools(add_tool: AddTool, ctx: *mut c_void, tools: &[ToolInfo]) -> RvStatus {
    for tool in tools {
        let Ok(json) = serde_json::to_string(tool) else {
            return RV_ERR_MISUSE;
        };
        let info = RvToolInfo {
            size: size_field::<RvToolInfo>(),
            reserved: 0,
            json: rv_str(&json),
        };
        // SAFETY: the caller passes the open call's function and `ctx`, and
        // `info` and `json` outlive the call.
        let status = unsafe { add_tool(ctx, &raw const info) };
        if status != RV_OK {
            return status;
        }
    }
    RV_OK
}

/// Answers `RV_PACK_RENDER`: copies what the Host lends, calls
/// [`Pack::render`] with it, and adds each tool the Pack lists. A refusal,
/// or a panic in the render, declines through the Host's `refuse`. The
/// instance is as it was after every outcome, so nothing is freed.
///
/// # Safety
/// `call` points to a whole `RvCall` whose `pack_run` is NULL or the
/// pointer [`new`] set, not yet deleted, and whose `args` is NULL or an
/// `RvPackRenderArgs` that follows the contract.
pub(super) unsafe fn render(call: *mut RvCall) -> RvStatus {
    // SAFETY: the caller makes `call` point to a whole `RvCall`, and the
    // Host deletes the instance only after this call returns.
    let Some(pack) = (unsafe { pack_of((*call).pack_run) }) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: for this verb `args` is NULL or an `RvPackRenderArgs`.
    let args = match unsafe { args::<RvPackRenderArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    // SAFETY: the Host keeps both strings valid for the call.
    let (entry, model) = unsafe { (read_str(args.entry), read_str(args.model)) };
    let (Some(entry), Some(model)) = (entry, model) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: the Host keeps the offered tools valid for the call.
    let offered = match unsafe { copy_offered(args) } {
        Ok(offered) => offered,
        Err(status) => return status,
    };
    // SAFETY: the Host lends `call->resources` for this call.
    let resources = match unsafe { super::read_resources(call) } {
        Ok(resources) => resources,
        Err(status) => return status,
    };
    let cx = RenderContext::new(entry, model).with_resources(resources);
    let rendered = panic::catch_unwind(AssertUnwindSafe(|| pack.render(&cx, offered)));
    let tools = match rendered {
        Ok(Ok(tools)) => tools,
        // SAFETY: `args` belongs to the open call.
        Ok(Err(refusal)) => return unsafe { refuse(args.refuse, args.ctx, &refusal) },
        Err(payload) => {
            let refusal = Refusal::new(format!(
                "the Pack panicked while it rendered: {}",
                panic_message(&*payload)
            ));
            // The payload belongs to the Pack, and its drop may panic.
            contain(move || drop(payload));
            // SAFETY: as above.
            return unsafe { refuse(args.refuse, args.ctx, &refusal) };
        }
    };
    // SAFETY: `args` belongs to the open call, and this is its thread.
    unsafe { add_tools(args.add_tool, args.ctx, &tools) }
}

/// A copy of the tools a render is offered.
///
/// # Safety
/// `args.offered` is NULL or points to `args.offered_len` readable
/// `RvToolInfo` values whose strings are valid, for the call.
unsafe fn copy_offered(args: &RvPackRenderArgs) -> Result<Vec<ToolInfo>, RvStatus> {
    if args.offered_len == 0 {
        return Ok(Vec::new());
    }
    let longest = isize::MAX as usize / size_of::<RvToolInfo>();
    if args.offered.is_null() || !args.offered.is_aligned() || args.offered_len > longest {
        return Err(RV_ERR_MISUSE);
    }
    // SAFETY: the pointer is not NULL, is aligned, and the length cannot
    // overflow a slice; the caller vouches that the values are readable.
    let offered = unsafe { slice::from_raw_parts(args.offered, args.offered_len) };
    // SAFETY: the caller vouches for each value's strings.
    offered
        .iter()
        .map(|info| unsafe { copy_tool(info) })
        .collect()
}

/// A copy of one offered tool.
///
/// # Safety
/// `info.json` is valid for its length, for the call.
unsafe fn copy_tool(info: &RvToolInfo) -> Result<ToolInfo, RvStatus> {
    if (info.size as usize) < size_of::<RvToolInfo>() {
        return Err(RV_ERR_UNSUPPORTED);
    }
    if info.reserved != 0 {
        return Err(RV_ERR_MISUSE);
    }
    // SAFETY: the caller vouches for the JSON string.
    let Some(json) = (unsafe { read_str(info.json) }) else {
        return Err(RV_ERR_MISUSE);
    };
    serde_json::from_str::<ToolInfo>(json).map_err(|_| RV_ERR_MISUSE)
}

/// Answers `RV_PACK_OPEN`: checks the Pack instance, the arguments, and
/// the `RvLua` table, and calls [`Pack::open`]. A panic becomes a refusal
/// through `args.refuse`.
///
/// # Safety
/// `call` points to a whole `RvCall` whose `pack_run` is NULL or the
/// pointer [`new`] set, not yet deleted, and whose `args` is NULL or an
/// `RvPackOpenArgs` that follows the contract.
pub(super) unsafe fn open(call: *mut RvCall) -> RvStatus {
    // SAFETY: the caller makes `call` point to a whole `RvCall`, and the
    // Host deletes the instance only after this call returns.
    let Some(pack) = (unsafe { pack_of((*call).pack_run) }) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: for this verb `args` is NULL or an `RvPackOpenArgs`.
    let args = match unsafe { args::<RvPackOpenArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    if args.lua.is_null() || !args.lua.is_aligned() {
        return RV_ERR_MISUSE;
    }
    // SAFETY: `args.lua` is non-NULL and aligned; `size` is its first field.
    let lua_size = unsafe { args.lua.cast::<u32>().read() };
    if (lua_size as usize) < size_of::<RvLua>() {
        return RV_ERR_UNSUPPORTED;
    }
    if args.env.kind != RV_TABLE {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the Host keeps `pack_id` valid for the call.
    let Some(pack_id) = (unsafe { read_str(args.pack_id) }) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: `args.lua` is whole and valid for the call.
    let lua = unsafe { LuaPrelude::from_raw(args.lua_cx, args.lua) };
    let env = LuaValue::from_raw(args.env);
    let opened = panic::catch_unwind(AssertUnwindSafe(|| pack.open(&lua, env, pack_id)));
    match opened {
        Ok(result) => lua.finish(result),
        Err(payload) => {
            let refusal = Refusal::new(format!(
                "the Pack panicked while opening its prelude: {}",
                panic_message(&*payload)
            ));
            contain(move || drop(payload));
            // SAFETY: `args` belongs to the open call.
            unsafe { refuse(args.refuse, args.ctx, &refusal) }
        }
    }
}

/// Answers `RV_PACK_HELP` with Pack prose and generic schemas or one
/// tool's notes. Both queries need only the loaded Plugin.
///
/// # Safety
/// `call` points to a whole `RvCall` whose `plugin` is NULL or the pointer
/// `load::<P>` set, and whose `args` is NULL or an `RvPackHelpArgs` that
/// follows the contract.
pub(super) unsafe fn help<P: Plugin>(call: *mut RvCall) -> RvStatus {
    // SAFETY: the caller makes `call` point to a whole `RvCall`.
    let query = unsafe { &*call };
    let plugin = query.plugin.cast::<P>();
    if plugin.is_null()
        || !query.plugin_host.is_null()
        || !query.plugin_run.is_null()
        || !query.pack_run.is_null()
        || !query.tool_call.is_null()
    {
        return RV_ERR_MISUSE;
    }
    // SAFETY: for this verb `args` is NULL or an `RvPackHelpArgs`.
    let args = match unsafe { args::<RvPackHelpArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    // SAFETY: the Host keeps both strings valid for the call.
    let (pack, tool) = unsafe { (read_str(args.pack), read_str(args.tool)) };
    let (Some(pack), Some(tool)) = (pack, tool) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: the Host keeps the loaded Plugin alive throughout the query.
    let plugin = unsafe { &*plugin };
    let answer = panic::catch_unwind(AssertUnwindSafe(|| {
        if tool.is_empty() {
            let text = P::PACKS
                .iter()
                .find(|info| info.name == pack)
                .map_or("", |info| info.help);
            (text, plugin.tools(pack))
        } else {
            (plugin.tool_help(pack, tool), Vec::new())
        }
    }));
    let (text, tools) = match answer {
        Ok(answer) => answer,
        Err(payload) => {
            let refusal = Refusal::new(format!(
                "the Plugin panicked while returning help: {}",
                panic_message(&*payload)
            ));
            contain(move || drop(payload));
            // SAFETY: `args` belongs to the open call.
            return unsafe { refuse(args.refuse, args.ctx, &refusal) };
        }
    };
    if !text.is_empty() {
        // SAFETY: `text` outlives this callback on the open query.
        let status = unsafe { (args.set_help)(args.ctx, rv_str(text)) };
        if status != RV_OK {
            return status;
        }
    }
    // SAFETY: the open query lends its own callback and context.
    unsafe { add_tools(args.add_tool, args.ctx, &tools) }
}

/// Answers `RV_PACK_DELETE`: drops the instance `RV_PACK_NEW` set,
/// containing a panic in its `Drop`.
///
/// # Safety
/// `call` points to a whole `RvCall` whose `pack_run` is NULL or the
/// pointer [`new`] set, not yet deleted, with no tool call of it still
/// open.
pub(super) unsafe fn delete(call: *mut RvCall) -> RvStatus {
    // SAFETY: the caller makes `call` point to a whole `RvCall`.
    let pack_run = unsafe { (*call).pack_run }.cast::<PackRun>();
    if pack_run.is_null() {
        return RV_ERR_MISUSE;
    }
    // SAFETY: a non-NULL `pack_run` is the `Box<PackRun>` a successful
    // `RV_PACK_NEW` leaked, and the Host deletes each instance once, so
    // this is its only free.
    let pack_run = unsafe { Box::from_raw(pack_run) };
    contain(move || drop(pack_run));
    RV_OK
}

/// The Pack behind `pack_run`, for as long as the Host keeps the instance,
/// or `None` when `pack_run` is NULL.
///
/// # Safety
/// A non-NULL `pack_run` is the pointer [`new`] set, and the Host deletes
/// the instance only after every use of the returned reference has ended.
pub(super) unsafe fn pack_of<'a>(pack_run: *mut std::ffi::c_void) -> Option<&'a dyn Pack> {
    // SAFETY: the caller guarantees a non-NULL `pack_run` is a live
    // `PackRun`.
    let pack_run = unsafe { pack_run.cast::<PackRun>().as_ref() }?;
    Some(&*pack_run.pack)
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use runvil_plugin_sys::{
        RV_ERR_LUA, RV_ERR_MISUSE, RV_ERR_REFUSED, RV_ERR_UNSUPPORTED, RV_OK, RV_PACK_DELETE,
        RV_PACK_HELP, RV_PACK_NEW, RV_PACK_OPEN, RV_PACK_RENDER, RV_STRING, RV_TABLE, RvBytes,
        RvCall, RvCx, RvIter, RvLua, RvMark, RvPackHelpArgs, RvPackOpenArgs, RvPackRenderArgs,
        RvStatus, RvStr, RvToolInfo, RvUserdataType, RvValue,
    };
    use serde_json::{Value, json};

    use super::PackRun;
    use crate::entry::{entry, read_str, rv_str, size_field};
    use crate::lua::{LuaError, LuaPrelude, LuaValue};
    use crate::testing::{self, Failure};
    use crate::{
        BoxFuture, Pack, PackInfo, Plugin, Refusal, RenderContext, ToolCall, ToolError, ToolInfo,
        ToolOutput,
    };

    /// How many `Counted` Pack instances are alive, for the one test that
    /// makes them.
    static COUNTED_LIVE: AtomicIsize = AtomicIsize::new(0);
    /// How many `BadTool` Pack instances are alive, for the one test that
    /// makes them.
    static BAD_TOOL_LIVE: AtomicIsize = AtomicIsize::new(0);

    fn schema() -> Value {
        json!({"type": "object", "properties": {}})
    }

    /// The call of a Pack whose tools are never called.
    fn uncalled<'a>() -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async { Ok(ToolOutput::trusted("")) })
    }

    /// A Plugin whose Pack `acme/one` counts its instances, whose Pack
    /// `acme/declines` refuses, whose Pack `acme/panics` panics, and whose
    /// Pack `acme/bad-tool` offers a tool the Host rejects.
    struct Maker;

    impl Plugin for Maker {
        const NAME: &'static str = "maker";
        const VERSION: &'static str = "1";
        const PACKS: &'static [PackInfo] = &[
            PackInfo::new("acme/one"),
            PackInfo::new("acme/declines"),
            PackInfo::new("acme/panics"),
            PackInfo::new("acme/bad-tool"),
        ];

        fn load(_resources: &str) -> Result<Maker, Refusal> {
            Ok(Maker)
        }

        fn new_pack(&self, pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
            match pack {
                "acme/one" => {
                    COUNTED_LIVE.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(Counted))
                }
                "acme/declines" => Err(Refusal::new("this run has no network")),
                "acme/bad-tool" => {
                    BAD_TOOL_LIVE.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(BadTool))
                }
                _ => panic!("boom"),
            }
        }
    }

    struct Counted;

    impl Pack for Counted {
        fn tools(&self) -> Vec<ToolInfo> {
            vec![
                ToolInfo::new("first", "The first tool.", schema()).with_wire_name("First"),
                ToolInfo::new("second", "The second tool.", schema()).with_changes_files(true),
            ]
        }

        fn call<'a>(&'a self, _call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
            uncalled()
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            COUNTED_LIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct BadTool;

    impl Pack for BadTool {
        fn tools(&self) -> Vec<ToolInfo> {
            vec![ToolInfo::new("Not A Segment", "A tool.", schema())]
        }

        fn call<'a>(&'a self, _call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
            uncalled()
        }
    }

    impl Drop for BadTool {
        fn drop(&mut self) {
            BAD_TOOL_LIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A Plugin that lists a Pack and keeps the default `new_pack`.
    struct NoMaker;

    impl Plugin for NoMaker {
        const NAME: &'static str = "no-maker";
        const VERSION: &'static str = "1";
        const PACKS: &'static [PackInfo] = &[PackInfo::new("acme/one")];

        fn load(_resources: &str) -> Result<NoMaker, Refusal> {
            Ok(NoMaker)
        }
    }

    #[test]
    fn a_pack_instance_is_made_lists_its_tools_and_is_deleted_once() {
        let loaded = testing::load::<Maker>().unwrap();
        let pack = loaded.new_pack("acme/one").unwrap();
        assert_eq!(COUNTED_LIVE.load(Ordering::SeqCst), 1);
        assert_eq!(
            pack.tools(),
            [
                ToolInfo::new("first", "The first tool.", schema()).with_wire_name("First"),
                ToolInfo::new("second", "The second tool.", schema()).with_changes_files(true),
            ]
        );
        assert!(!pack.tools()[0].changes_files, "no flag unless it is set");
        drop(pack);
        assert_eq!(COUNTED_LIVE.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_refusal_reaches_the_host_with_its_reason() {
        let loaded = testing::load::<Maker>().unwrap();
        let failure = loaded.new_pack("acme/declines").unwrap_err();
        assert_eq!(
            failure,
            Failure::Refused("this run has no network".to_owned())
        );
    }

    #[test]
    fn a_panic_while_the_instance_is_made_becomes_a_refusal() {
        let loaded = testing::load::<Maker>().unwrap();
        let failure = loaded.new_pack("acme/panics").unwrap_err();
        assert_eq!(
            failure,
            Failure::Refused("the Pack panicked while it was made: boom".to_owned())
        );
    }

    #[test]
    fn a_tool_the_host_rejects_frees_the_instance() {
        let loaded = testing::load::<Maker>().unwrap();
        let failure = loaded.new_pack("acme/bad-tool").unwrap_err();
        assert_eq!(
            failure,
            Failure::Misused("the tool's name is not one name segment, such as `fetch`")
        );
        assert_eq!(BAD_TOOL_LIVE.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_plugin_that_keeps_the_default_new_pack_refuses() {
        let loaded = testing::load::<NoMaker>().unwrap();
        let failure = loaded.new_pack("acme/one").unwrap_err();
        assert_eq!(
            failure,
            Failure::Refused(
                "the Plugin no-maker makes no instance of the Pack acme/one".to_owned()
            )
        );
    }

    /// A change to a render's arguments that breaks one rule.
    type Edit = fn(&mut RvPackRenderArgs, &mut [RvToolInfo]);

    /// What a render's hand-built Host recorded.
    #[derive(Default)]
    struct Recorder {
        /// Each tool added, as the Host reads it.
        added: Vec<ToolInfo>,
        /// The reason of each refusal.
        refusals: Vec<String>,
        /// The status `add_tool` returns for the tool at this index.
        fail_at: Option<usize>,
    }

    /// `add_tool` of a hand-built Host: records the tool and fails the
    /// one at `fail_at`.
    unsafe extern "C" fn record_tool(ctx: *mut c_void, info: *const RvToolInfo) -> RvStatus {
        // SAFETY: the test passes a `Recorder` as `ctx`, and the entry point
        // passes a readable `RvToolInfo` with valid JSON text.
        let (recorder, info) = unsafe { (&mut *ctx.cast::<Recorder>(), &*info) };
        if info.reserved != 0 {
            return RV_ERR_MISUSE;
        }
        // SAFETY: the entry point's JSON string is valid for the call.
        let json = unsafe { read_str(info.json) }.unwrap();
        if recorder.fail_at == Some(recorder.added.len()) {
            return RV_ERR_MISUSE;
        }
        recorder.added.push(serde_json::from_str(json).unwrap());
        RV_OK
    }

    /// `refuse` of a hand-built Host: records the reason.
    unsafe extern "C" fn record_refusal(ctx: *mut c_void, reason: RvStr) -> RvStatus {
        // SAFETY: the test passes a `Recorder` as `ctx`, and the entry point's
        // reason is valid for the call.
        let (recorder, reason) =
            unsafe { (&mut *ctx.cast::<Recorder>(), read_str(reason).unwrap()) };
        recorder.refusals.push(reason.to_owned());
        RV_ERR_REFUSED
    }

    /// What a render's Pack does.
    #[derive(Clone, Copy)]
    enum Renders {
        /// Keeps the default.
        Default,
        /// Hides `second`, shows `first` as `Look`, and adds `lite`.
        Reshapes,
        /// Refuses.
        Refuses,
        /// Panics.
        Panics,
        /// Panics with a payload whose drop panics too.
        PanicsWithBomb,
    }

    /// A panic payload whose drop panics.
    struct Bomb;

    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("the payload's drop panics");
        }
    }

    impl Pack for Renders {
        fn tools(&self) -> Vec<ToolInfo> {
            Vec::new()
        }

        fn call<'a>(&'a self, _call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
            uncalled()
        }

        fn render(
            &self,
            cx: &RenderContext<'_>,
            offered: Vec<ToolInfo>,
        ) -> Result<Vec<ToolInfo>, Refusal> {
            match self {
                Renders::Default => Ok(offered),
                Renders::Reshapes => {
                    let mut shown: Vec<ToolInfo> = offered
                        .into_iter()
                        .filter(|tool| tool.name != "second")
                        .map(|tool| tool.with_wire_name("Look"))
                        .collect();
                    shown.push(ToolInfo::new(
                        "lite",
                        format!("seen by {} in {}", cx.model, cx.entry),
                        schema(),
                    ));
                    Ok(shown)
                }
                Renders::Refuses => Err(Refusal::new("no tools for this model")),
                Renders::Panics => panic!("boom"),
                Renders::PanicsWithBomb => std::panic::panic_any(Bomb),
            }
        }
    }

    const ENTRY: &str = "entry-1";
    const MODEL: &str = r#"{"name":"m"}"#;

    /// The two tools a section offered, in the Host's own form.
    fn offered() -> Vec<ToolInfo> {
        vec![
            ToolInfo::new("first", "The first tool.", schema()).with_wire_name("First"),
            ToolInfo::new("second", "The second tool.", schema()).with_changes_files(true),
        ]
    }

    /// Sends `RV_PACK_RENDER` for an instance of `pack` with `offered`, to
    /// a Host that records what the entry point does, and returns the
    /// status and the record. `edit` may break the arguments first.
    fn render_with(
        pack: Renders,
        fail_at: Option<usize>,
        edit: impl FnOnce(&mut RvPackRenderArgs, &mut [RvToolInfo]),
    ) -> (RvStatus, Recorder) {
        let tools = offered();
        let jsons: Vec<String> = tools
            .iter()
            .map(|tool| serde_json::to_string(tool).unwrap())
            .collect();
        let mut values: Vec<RvToolInfo> = jsons
            .iter()
            .map(|json| RvToolInfo {
                size: size_field::<RvToolInfo>(),
                reserved: 0,
                json: rv_str(json),
            })
            .collect();
        let mut recorder = Recorder {
            fail_at,
            ..Recorder::default()
        };
        let mut args = RvPackRenderArgs {
            size: size_field::<RvPackRenderArgs>(),
            reserved: 0,
            ctx: (&raw mut recorder).cast(),
            entry: rv_str(ENTRY),
            model: rv_str(MODEL),
            offered: values.as_ptr(),
            offered_len: values.len(),
            refuse: record_refusal,
            add_tool: record_tool,
        };
        edit(&mut args, &mut values);
        let pack_run = Box::into_raw(Box::new(PackRun {
            pending: None,
            pack: Box::new(pack),
        }));
        let mut call = RvCall {
            size: size_field::<RvCall>(),
            verb: RV_PACK_RENDER,
            host: &raw const testing::HOST,
            plugin_host: ptr::null_mut(),
            plugin_run: ptr::null_mut(),
            plugin: ptr::null_mut(),
            pack_run: pack_run.cast(),
            args: (&raw const args).cast(),
            tool_call: ptr::null_mut(),
            resources: rv_str("{}"),
        };
        // SAFETY: the call, the arguments, the tools, and the recorder
        // follow the contract and outlive the call; `Maker` is never read.
        let status = unsafe { entry::<Maker>(&raw mut call) };
        // SAFETY: `pack_run` is the box leaked above, freed once, with no
        // call of it still open.
        drop(unsafe { Box::from_raw(pack_run) });
        (status, recorder)
    }

    #[test]
    fn a_render_that_keeps_the_default_lists_the_offered_tools_as_they_came() {
        let (status, recorder) = render_with(Renders::Default, None, |_, _| {});
        assert_eq!(status, RV_OK);
        assert_eq!(recorder.added, offered());
        assert_eq!(recorder.refusals, Vec::<String>::new());
    }

    #[test]
    fn a_render_may_rename_hide_and_add_and_reads_the_entry_and_the_model() {
        let (status, recorder) = render_with(Renders::Reshapes, None, |_, _| {});
        assert_eq!(status, RV_OK);
        assert_eq!(
            recorder.added,
            [
                ToolInfo::new("first", "The first tool.", schema()).with_wire_name("Look"),
                ToolInfo::new("lite", format!("seen by {MODEL} in {ENTRY}"), schema()),
            ]
        );
    }

    #[test]
    fn a_render_that_offers_nothing_adds_nothing_even_with_a_null_pointer() {
        let (status, recorder) = render_with(Renders::Default, None, |args, _| {
            args.offered = ptr::null();
            args.offered_len = 0;
        });
        assert_eq!(status, RV_OK);
        assert_eq!(recorder.added, Vec::<ToolInfo>::new());
    }

    #[test]
    fn a_refusal_of_a_render_reaches_the_host_with_its_reason() {
        let (status, recorder) = render_with(Renders::Refuses, None, |_, _| {});
        assert_eq!(status, RV_ERR_REFUSED);
        assert_eq!(recorder.refusals, ["no tools for this model"]);
        assert_eq!(recorder.added, Vec::<ToolInfo>::new());
    }

    #[test]
    fn a_panic_in_a_render_becomes_a_refusal() {
        let (status, recorder) = render_with(Renders::Panics, None, |_, _| {});
        assert_eq!(status, RV_ERR_REFUSED);
        assert_eq!(
            recorder.refusals,
            ["the Pack panicked while it rendered: boom"]
        );
    }

    #[test]
    fn a_panic_payload_whose_drop_panics_is_contained_and_the_render_is_refused() {
        let (status, recorder) = render_with(Renders::PanicsWithBomb, None, |_, _| {});
        assert_eq!(status, RV_ERR_REFUSED);
        assert_eq!(
            recorder.refusals,
            ["the Pack panicked while it rendered: a panic payload that is not text"]
        );
    }

    #[test]
    fn a_status_from_add_tool_stops_the_render_and_is_returned() {
        let (status, recorder) = render_with(Renders::Default, Some(1), |_, _| {});
        assert_eq!(status, RV_ERR_MISUSE);
        assert_eq!(recorder.added, offered()[..1]);
    }

    #[test]
    fn a_render_the_host_breaks_is_a_misuse_or_unsupported() {
        let cases: [(&str, Edit, RvStatus); 9] = [
            (
                "offered tools with a NULL pointer",
                |args, _| args.offered = ptr::null(),
                RV_ERR_MISUSE,
            ),
            (
                "a misaligned pointer",
                |args, _| args.offered = args.offered.cast::<u8>().wrapping_add(1).cast(),
                RV_ERR_MISUSE,
            ),
            (
                "an entry that is not UTF-8",
                |args, _| {
                    args.entry = RvStr {
                        ptr: [0xff_u8].as_ptr().cast(),
                        len: 1,
                    };
                },
                RV_ERR_MISUSE,
            ),
            (
                "a model with a NULL pointer",
                |args, _| {
                    args.model = RvStr {
                        ptr: ptr::null(),
                        len: 2,
                    };
                },
                RV_ERR_MISUSE,
            ),
            (
                "a struct shorter than this crate's",
                |args, _| args.size = 8,
                RV_ERR_UNSUPPORTED,
            ),
            (
                "an offered tool struct shorter than this crate's",
                |_, tools| tools[1].size = 8,
                RV_ERR_UNSUPPORTED,
            ),
            (
                "an offered tool with a nonzero reserved field",
                |_, tools| tools[0].reserved = 1,
                RV_ERR_MISUSE,
            ),
            (
                "an offered tool whose json has a NULL pointer",
                |_, tools| {
                    tools[0].json = RvStr {
                        ptr: ptr::null(),
                        len: 5,
                    };
                },
                RV_ERR_MISUSE,
            ),
            (
                "an offered tool whose json is invalid JSON",
                |_, tools| tools[0].json = rv_str("{not json"),
                RV_ERR_MISUSE,
            ),
        ];
        for (what, edit, expected) in cases {
            let (status, recorder) = render_with(Renders::Default, None, edit);
            assert_eq!(status, expected, "{what}");
            assert_eq!(recorder.added, Vec::<ToolInfo>::new(), "{what}");
        }
    }

    #[test]
    fn a_render_without_its_instance_or_its_arguments_is_a_misuse() {
        let mut call = RvCall {
            size: size_field::<RvCall>(),
            verb: RV_PACK_RENDER,
            host: &raw const testing::HOST,
            plugin_host: ptr::null_mut(),
            plugin_run: ptr::null_mut(),
            plugin: ptr::null_mut(),
            pack_run: ptr::null_mut(),
            args: ptr::null(),
            tool_call: ptr::null_mut(),
            resources: rv_str("{}"),
        };
        // SAFETY: the entry point checks the instance pointer first.
        assert_eq!(unsafe { entry::<Maker>(&raw mut call) }, RV_ERR_MISUSE);
        let pack_run = Box::into_raw(Box::new(PackRun {
            pending: None,
            pack: Box::new(Renders::Default),
        }));
        call.pack_run = pack_run.cast();
        // SAFETY: the entry point checks `args` before it reads through it.
        assert_eq!(unsafe { entry::<Maker>(&raw mut call) }, RV_ERR_MISUSE);
        // SAFETY: `pack_run` is the box leaked above, freed once.
        drop(unsafe { Box::from_raw(pack_run) });
    }

    #[test]
    fn a_pack_verb_without_its_instance_is_a_misuse() {
        for verb in [RV_PACK_NEW, RV_PACK_DELETE, RV_PACK_OPEN] {
            let mut call = RvCall {
                size: size_field::<RvCall>(),
                verb,
                host: &raw const testing::HOST,
                plugin_host: ptr::null_mut(),
                plugin_run: ptr::null_mut(),
                plugin: ptr::null_mut(),
                pack_run: ptr::null_mut(),
                args: ptr::null(),
                tool_call: ptr::null_mut(),
                resources: rv_str("{}"),
            };
            // SAFETY: the entry point checks the instance pointer each
            // verb needs before it reads anything else.
            assert_eq!(unsafe { entry::<Maker>(&raw mut call) }, RV_ERR_MISUSE);
        }
    }

    /// What a Pack's `open` does in the `RV_PACK_OPEN` tests.
    #[derive(Clone, Copy)]
    enum Opens {
        Default,
        SetsField,
        RaisesError,
        Panics,
        PanicsWithRecursiveBomb,
    }

    struct RecursiveBomb;

    impl Drop for RecursiveBomb {
        fn drop(&mut self) {
            std::panic::panic_any(RecursiveBomb);
        }
    }

    impl Pack for Opens {
        fn tools(&self) -> Vec<ToolInfo> {
            Vec::new()
        }

        fn call<'a>(&'a self, _call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
            uncalled()
        }

        fn open<'a>(
            &self,
            lua: &LuaPrelude<'a>,
            env: LuaValue<'a>,
            pack_id: &str,
        ) -> Result<(), LuaError> {
            match self {
                Opens::Default => {
                    let _ = (lua, env, pack_id);
                    Err(LuaError::from_status(RV_ERR_UNSUPPORTED, ""))
                }
                Opens::SetsField => {
                    let s = lua.new_string(pack_id.as_bytes())?;
                    lua.set_field(env, "id", s)
                }
                Opens::RaisesError => Err(LuaError::new("bad prelude setup")),
                Opens::Panics => panic!("open boom"),
                Opens::PanicsWithRecursiveBomb => std::panic::panic_any(RecursiveBomb),
            }
        }
    }

    unsafe extern "C" fn stub_raise(_cx: RvCx, _msg: RvStr) -> RvStatus {
        RV_ERR_LUA
    }
    unsafe extern "C" fn stub_error_message(_cx: RvCx, out: *mut RvStr) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = rv_str("stub error") };
        RV_OK
    }
    unsafe extern "C" fn stub_clear(_cx: RvCx) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_mark(_cx: RvCx, out: *mut RvMark) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = RvMark { bits: 1 } };
        RV_OK
    }
    unsafe extern "C" fn stub_release(_cx: RvCx, _mark: RvMark) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_new_string(
        _cx: RvCx,
        _bytes: RvBytes,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe {
            *out = RvValue {
                kind: RV_STRING,
                reserved: 0,
                payload: 10,
            };
        }
        RV_OK
    }
    unsafe extern "C" fn stub_string_bytes(
        _cx: RvCx,
        _string: RvValue,
        _out: *mut RvBytes,
    ) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_new_table(
        _cx: RvCx,
        _l: u32,
        _f: u32,
        _flags: u32,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe {
            *out = RvValue {
                kind: RV_TABLE,
                reserved: 0,
                payload: 20,
            };
        }
        RV_OK
    }
    unsafe extern "C" fn stub_table_op(_cx: RvCx, _t: RvValue) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_is_list(_cx: RvCx, _v: RvValue, out: *mut u32) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = 0 };
        RV_OK
    }
    unsafe extern "C" fn stub_get(
        _cx: RvCx,
        _o: RvValue,
        _k: RvValue,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }
    unsafe extern "C" fn stub_get_field(
        _cx: RvCx,
        _o: RvValue,
        _n: RvStr,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }
    unsafe extern "C" fn stub_set(_cx: RvCx, _o: RvValue, _k: RvValue, _v: RvValue) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_set_field(
        _cx: RvCx,
        _o: RvValue,
        _n: RvStr,
        _v: RvValue,
    ) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_raw_len(_cx: RvCx, _t: RvValue, out: *mut i64) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = 0 };
        RV_OK
    }
    unsafe extern "C" fn stub_set_mt(_cx: RvCx, _t: RvValue, _mt: RvValue) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_raw_eq(
        _cx: RvCx,
        _a: RvValue,
        _b: RvValue,
        out: *mut u32,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = 0 };
        RV_OK
    }
    unsafe extern "C" fn stub_iter_begin(_cx: RvCx, _t: RvValue, out: *mut RvIter) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = RvIter { bits: 1 } };
        RV_OK
    }
    unsafe extern "C" fn stub_iter_next(
        _cx: RvCx,
        _i: RvIter,
        _k: *mut RvValue,
        _v: *mut RvValue,
        done: *mut u32,
    ) -> RvStatus {
        // SAFETY: `done` is a writable pointer in the caller's stack frame.
        unsafe { *done = 1 };
        RV_OK
    }
    unsafe extern "C" fn stub_new_fn(
        _cx: RvCx,
        _info: *const runvil_plugin_sys::RvFunctionInfo,
        _data: *mut c_void,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }
    unsafe extern "C" fn stub_call(
        _cx: RvCx,
        _c: RvValue,
        _a: *const RvValue,
        _na: usize,
        _r: *mut RvValue,
        _nr: usize,
    ) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_return_values(
        _cx: RvCx,
        _v: *const RvValue,
        _count: usize,
    ) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_new_ud(
        _cx: RvCx,
        _ty: *const RvUserdataType,
        _data: *mut c_void,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }
    unsafe extern "C" fn stub_ud_data(
        _cx: RvCx,
        _v: RvValue,
        _ty: *const RvUserdataType,
        out: *mut *mut c_void,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = ptr::null_mut() };
        RV_OK
    }
    unsafe extern "C" fn stub_get_uv(
        _cx: RvCx,
        _v: RvValue,
        _ty: *const RvUserdataType,
        _idx: u32,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }
    unsafe extern "C" fn stub_set_uv(
        _cx: RvCx,
        _v: RvValue,
        _ty: *const RvUserdataType,
        _idx: u32,
        _item: RvValue,
    ) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn stub_from_json(
        _cx: RvCx,
        _who: RvStr,
        _json: RvStr,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }
    unsafe extern "C" fn stub_to_json(
        _cx: RvCx,
        _who: RvStr,
        _val: RvValue,
        out: *mut RvValue,
    ) -> RvStatus {
        // SAFETY: `out` is a writable pointer in the caller's stack frame.
        unsafe { *out = LuaValue::nil().raw() };
        RV_OK
    }

    static STUB_LUA: RvLua = RvLua {
        size: size_field::<RvLua>(),
        reserved: 0,
        raise: stub_raise,
        error_message: stub_error_message,
        clear_error: stub_clear,
        check_cancel: stub_clear,
        mark: stub_mark,
        release_to: stub_release,
        new_string: stub_new_string,
        string_bytes: stub_string_bytes,
        new_table: stub_new_table,
        mark_list: stub_table_op,
        is_list: stub_is_list,
        get: stub_get,
        get_field: stub_get_field,
        raw_get: stub_get,
        set: stub_set,
        set_field: stub_set_field,
        raw_len: stub_raw_len,
        set_metatable: stub_set_mt,
        raw_equal: stub_raw_eq,
        iter_begin: stub_iter_begin,
        iter_next: stub_iter_next,
        new_function: stub_new_fn,
        call: stub_call,
        return_values: stub_return_values,
        new_userdata: stub_new_ud,
        userdata_data: stub_ud_data,
        get_user_value: stub_get_uv,
        set_user_value: stub_set_uv,
        from_json: stub_from_json,
        to_json: stub_to_json,
    };

    #[test]
    fn open_runs_sets_fields_raises_errors_and_contains_panics() {
        for (pack, expected) in [
            (Opens::Default, RV_ERR_UNSUPPORTED),
            (Opens::SetsField, RV_OK),
            (Opens::RaisesError, RV_ERR_LUA),
            (Opens::Panics, RV_ERR_REFUSED),
            (Opens::PanicsWithRecursiveBomb, RV_ERR_REFUSED),
        ] {
            let mut recorder = Recorder::default();
            let args = RvPackOpenArgs {
                size: size_field::<RvPackOpenArgs>(),
                reserved: 0,
                ctx: (&raw mut recorder).cast(),
                lua_cx: RvCx { bits: 1 },
                pack_id: rv_str("url"),
                env: RvValue {
                    kind: RV_TABLE,
                    reserved: 0,
                    payload: 1,
                },
                lua: &raw const STUB_LUA,
                refuse: record_refusal,
            };
            let pack_run = Box::into_raw(Box::new(PackRun {
                pending: None,
                pack: Box::new(pack),
            }));
            let mut call = RvCall {
                size: size_field::<RvCall>(),
                verb: RV_PACK_OPEN,
                host: &raw const testing::HOST,
                plugin_host: ptr::null_mut(),
                plugin_run: ptr::null_mut(),
                plugin: ptr::null_mut(),
                pack_run: pack_run.cast(),
                args: (&raw const args).cast(),
                tool_call: ptr::null_mut(),
                resources: rv_str("{}"),
            };
            // SAFETY: the call and arguments follow the contract.
            let status = unsafe { entry::<Maker>(&raw mut call) };
            // SAFETY: `pack_run` was leaked above and is freed once here.
            drop(unsafe { Box::from_raw(pack_run) });
            assert_eq!(status, expected);
            if matches!(pack, Opens::Panics) {
                assert_eq!(
                    recorder.refusals,
                    ["the Pack panicked while opening its prelude: open boom"]
                );
            }
            if matches!(pack, Opens::PanicsWithRecursiveBomb) {
                assert_eq!(
                    recorder.refusals,
                    [
                        "the Pack panicked while opening its prelude: a panic payload that is not text"
                    ]
                );
            }
        }
    }

    struct Documented;

    impl Plugin for Documented {
        const NAME: &'static str = "documented";
        const VERSION: &'static str = "1";
        const PACKS: &'static [PackInfo] = &[
            PackInfo::new("acme/docs")
                .description("Has prelude help and tool help")
                .help("# acme/docs Prelude\n\nUse `docs.ping()`.\n"),
            PackInfo::new("acme/bare"),
            PackInfo::new("acme/broken"),
            PackInfo::new("acme/panics"),
        ];

        fn load(_resources: &str) -> Result<Documented, Refusal> {
            Ok(Documented)
        }

        fn tools(&self, pack: &str) -> Vec<ToolInfo> {
            match pack {
                "acme/docs" => offered(),
                "acme/broken" => vec![ToolInfo::new("bad", "Broken", json!([]))],
                "acme/panics" => panic!("schema boom"),
                _ => Vec::new(),
            }
        }

        fn tool_help(&self, pack: &str, tool: &str) -> &str {
            match (pack, tool) {
                ("acme/docs", "fetch") => "Returns JSON `{ \"ok\": true }`.",
                ("acme/docs", "panics") => panic!("help boom"),
                _ => "",
            }
        }
    }

    #[test]
    fn help_uses_generic_schemas_even_when_the_factory_refuses() {
        let loaded = testing::load::<Documented>().unwrap();
        assert_eq!(loaded.pack_tools("acme/docs"), Ok(offered()));
        assert_eq!(loaded.pack_tools("acme/bare"), Ok(Vec::new()));
        assert_eq!(
            loaded.pack_tools("acme/broken"),
            Err(Failure::Misused(
                "the tool's input schema is not a JSON object"
            ))
        );
        assert_eq!(
            loaded.pack_help("acme/panics"),
            Err(Failure::Refused(
                "the Plugin panicked while returning help: schema boom".into()
            ))
        );
        assert_eq!(loaded.tool_help("acme/panics", "fetch"), Ok(String::new()));
        assert!(matches!(
            loaded.new_pack("acme/docs"),
            Err(Failure::Refused(_))
        ));
    }

    #[test]
    fn pack_help_and_tool_help_answer_via_rv_pack_help() {
        let loaded = testing::load::<Documented>().unwrap();
        assert_eq!(
            loaded.pack_help("acme/docs").unwrap(),
            "# acme/docs Prelude\n\nUse `docs.ping()`.\n"
        );
        assert_eq!(loaded.pack_help("acme/bare").unwrap(), "");
        assert_eq!(
            loaded.tool_help("acme/docs", "fetch").unwrap(),
            "Returns JSON `{ \"ok\": true }`."
        );
        assert_eq!(loaded.tool_help("acme/docs", "missing").unwrap(), "");
        assert_eq!(
            loaded.tool_help("acme/docs", "panics").unwrap_err(),
            Failure::Refused("the Plugin panicked while returning help: help boom".to_owned())
        );
    }

    #[test]
    fn pack_help_rejects_missing_plugin_short_args_and_invalid_utf8() {
        unsafe extern "C" fn noop_set_help(_ctx: *mut c_void, _help: RvStr) -> RvStatus {
            RV_OK
        }

        let mut call = RvCall {
            size: size_field::<RvCall>(),
            verb: RV_PACK_HELP,
            host: &raw const testing::HOST,
            plugin_host: ptr::null_mut(),
            plugin_run: ptr::null_mut(),
            plugin: ptr::null_mut(),
            pack_run: ptr::null_mut(),
            args: ptr::null(),
            tool_call: ptr::null_mut(),
            resources: rv_str("{}"),
        };
        // SAFETY: `entry` checks `call->plugin` first.
        assert_eq!(unsafe { entry::<Documented>(&raw mut call) }, RV_ERR_MISUSE);

        let plugin = Box::into_raw(Box::new(Documented));
        call.plugin = plugin.cast();
        // SAFETY: `entry` checks `call->args` before dereferencing it.
        assert_eq!(unsafe { entry::<Documented>(&raw mut call) }, RV_ERR_MISUSE);

        let short = RvPackHelpArgs {
            size: 8,
            reserved: 0,
            ctx: ptr::null_mut(),
            pack: rv_str("acme/docs"),
            tool: rv_str(""),
            refuse: record_refusal,
            set_help: noop_set_help,
            add_tool: record_tool,
        };
        call.args = (&raw const short).cast();
        // SAFETY: `short` is whole; only its `size` field claims less.
        let short_status = unsafe { entry::<Documented>(&raw mut call) };
        assert_eq!(short_status, RV_ERR_UNSUPPORTED);

        let bad_utf8 = RvPackHelpArgs {
            size: size_field::<RvPackHelpArgs>(),
            reserved: 0,
            ctx: ptr::null_mut(),
            pack: RvStr {
                ptr: [0xff_u8].as_ptr().cast(),
                len: 1,
            },
            tool: rv_str(""),
            refuse: record_refusal,
            set_help: noop_set_help,
            add_tool: record_tool,
        };
        call.args = (&raw const bad_utf8).cast();
        // SAFETY: `bad_utf8` points at 1 readable non-UTF-8 byte.
        assert_eq!(unsafe { entry::<Documented>(&raw mut call) }, RV_ERR_MISUSE);

        // SAFETY: `plugin` was allocated by `Box::into_raw` above and freed once.
        drop(unsafe { Box::from_raw(plugin) });
    }
}
