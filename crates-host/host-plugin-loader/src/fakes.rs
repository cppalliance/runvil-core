#![cfg(test)]
//! Fake entry points for the unit tests: a closure-driven [`scripted_entry`]
//! plus `fake!` and `pack_fake!` macros for thread-spanning lifecycle tests,
//! the helpers that call the Host's C functions the way a Plugin does, and
//! [`CallPoller`] / [`block_on`] to drive a tool call's future.

use std::cell::RefCell;
use std::ffi::c_void;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::Duration;

use runvil_plugin::testing::TestCall;
use runvil_plugin::{Pack, PackRegistry, ToolContext, ToolFiles, VfsError, VfsOp, VfsOutcome};
pub(crate) use runvil_plugin_sys::{
    PluginEntry, RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_ERR_FILE, RV_ERR_MISUSE, RV_ERR_REFUSED,
    RV_ERR_UNSUPPORTED, RV_FILE_ERROR_IS_A_DIRECTORY, RV_FILE_ERROR_NOT_A_DIRECTORY,
    RV_FILE_ERROR_NOT_FOUND, RV_FILE_ERROR_OTHER, RV_FILE_TYPE_DIRECTORY, RV_FILE_TYPE_FILE,
    RV_HOST_ATTACH, RV_HOST_DETACH, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT, RV_OK, RV_PACK_DELETE,
    RV_PACK_HELP, RV_PACK_NEW, RV_PACK_OBSERVE_REPLAY, RV_PACK_OPEN, RV_PACK_RENDER, RV_PENDING,
    RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD, RV_RESULT_BACKEND, RV_RESULT_INVALID_ARGUMENTS,
    RV_RESULT_OTHER, RV_RESULT_TRANSPORT, RV_RESULT_TRUSTED, RV_RESULT_UNTRUSTED, RV_RUN_BEGIN,
    RV_RUN_END, RV_TOOL_CALL, RV_TOOL_CANCEL, RvAttachArgs, RvBytes, RvCall, RvFileAnswer, RvHost,
    RvLoadArgs, RvPackHelpArgs, RvPackInfo, RvPackNewArgs, RvPackObserveReplayArgs, RvPackOpenArgs,
    RvPackRenderArgs, RvPluginInfo, RvResultKind, RvRunBeginArgs, RvStatus, RvStr, RvToolCallArgs,
    RvToolInfo, RvToolResult, RvVerb, RvWaker,
};
use runvil_types::{BoxFuture, Error, ToolDescriptor, ToolId, ToolOutput};
use serde_json::Value;
pub(crate) use serde_json::json;

use crate::plugin::{self, HOST, HostResources, Plugin, PluginInfo, insert_plugin, load_plugin};

/// A status no verb returns, for a fake that fails with its own code.
pub(crate) const ODD_STATUS: RvStatus = 77;

/// The name of the Pack a fake inserts.
pub(crate) const FAKE_PACK: &str = "acme/fake";

/// The parameters of a fake's tools: an object with no properties.
pub(crate) const NO_PARAMETERS: &str = r#"{"type":"object","properties":{}}"#;

/// The instance a Pack fake Plugin sets.
pub(crate) const PLUGIN_TAG: usize = 0x100;

/// The `pack_run` a well-behaved fake `RV_PACK_NEW` sets.
pub(crate) const PACK_TAG: usize = 0x200;

type Handler = Box<dyn FnMut(*mut RvCall) -> RvStatus>;

/// Per-thread state for [`scripted_entry`], enabling table-driven tests
/// to pass closures for any verb while automatically checking
/// [`contract_holds`] on every verb.
pub(crate) struct ScriptedState {
    on_load: Option<Handler>,
    on_new: Option<Handler>,
    on_render: Option<Handler>,
    on_step: Option<Handler>,
    pub(crate) unloads: usize,
    pub(crate) deletes: usize,
    pub(crate) cancels: usize,
    pub(crate) well_formed: bool,
}

impl Default for ScriptedState {
    fn default() -> Self {
        Self {
            on_load: None,
            on_new: None,
            on_render: None,
            on_step: None,
            unloads: 0,
            deletes: 0,
            cancels: 0,
            well_formed: true,
        }
    }
}

thread_local! {
    static SCRIPTED: RefCell<ScriptedState> = RefCell::new(ScriptedState::default());
}

/// C entry point that dispatches verbs to the current thread's
/// [`ScriptedState`] closures and checks [`contract_holds`] on every call.
pub(crate) extern "C" fn scripted_entry(call: *mut RvCall) -> RvStatus {
    let v = verb(call);
    let known_verb = matches!(
        v,
        RV_PLUGIN_LOAD
            | RV_PLUGIN_UNLOAD
            | RV_HOST_ATTACH
            | RV_HOST_DETACH
            | RV_RUN_BEGIN
            | RV_RUN_END
            | RV_PACK_NEW
            | RV_PACK_DELETE
            | RV_PACK_RENDER
            | RV_TOOL_CALL
            | RV_TOOL_CANCEL
    );
    let holds =
        !known_verb || (v == RV_PLUGIN_UNLOAD && plugin(call).is_null()) || contract_holds(call, v);
    let mut handler = SCRIPTED.with(|cell| {
        let mut s = cell.borrow_mut();
        s.well_formed &= holds;
        match v {
            RV_PLUGIN_LOAD => s.on_load.take(),
            RV_PLUGIN_UNLOAD => {
                s.unloads += 1;
                None
            }
            RV_PACK_NEW => s.on_new.take(),
            RV_PACK_DELETE => {
                s.deletes += 1;
                None
            }
            RV_PACK_RENDER => s.on_render.take(),
            RV_TOOL_CALL => s.on_step.take(),
            RV_TOOL_CANCEL => {
                s.cancels += 1;
                None
            }
            _ => None,
        }
    });
    let status = if let Some(f) = handler.as_mut() {
        f(call)
    } else {
        match v {
            RV_PLUGIN_LOAD => {
                set_plugin(call, instance(PLUGIN_TAG));
                describe(call, "fake", "1.0.0");
                insert_pack(call, FAKE_PACK, "A fake Pack")
            }
            RV_PACK_NEW => {
                set_pack_run(call, instance(PACK_TAG));
                add_tool(call, "tool")
            }
            RV_PLUGIN_UNLOAD | RV_PACK_DELETE | RV_TOOL_CANCEL | RV_HOST_ATTACH
            | RV_HOST_DETACH | RV_RUN_BEGIN | RV_RUN_END => RV_OK,
            _ => RV_ERR_UNSUPPORTED,
        }
    };
    if let Some(f) = handler {
        SCRIPTED.with(|cell| {
            let mut s = cell.borrow_mut();
            match v {
                RV_PLUGIN_LOAD => s.on_load = Some(f),
                RV_PACK_NEW => s.on_new = Some(f),
                RV_PACK_RENDER => s.on_render = Some(f),
                RV_TOOL_CALL => s.on_step = Some(f),
                _ => {}
            }
        });
    }
    status
}

/// Resets [`SCRIPTED`] with `on_load` and returns [`scripted_entry`].
pub(crate) fn script_load(on_load: impl FnMut(*mut RvCall) -> RvStatus + 'static) -> PluginEntry {
    SCRIPTED.with(|cell| {
        *cell.borrow_mut() = ScriptedState {
            on_load: Some(Box::new(on_load)),
            ..ScriptedState::default()
        };
    });
    scripted_entry
}

/// Resets [`SCRIPTED`] with `on_new` and returns [`scripted_entry`].
pub(crate) fn script_pack_new(
    on_new: impl FnMut(*mut RvCall) -> RvStatus + 'static,
) -> PluginEntry {
    SCRIPTED.with(|cell| {
        *cell.borrow_mut() = ScriptedState {
            on_new: Some(Box::new(on_new)),
            ..ScriptedState::default()
        };
    });
    scripted_entry
}

/// Resets [`SCRIPTED`] with `on_new` and `on_render` and returns [`scripted_entry`].
pub(crate) fn script_render(
    on_new: impl FnMut(*mut RvCall) -> RvStatus + 'static,
    on_render: impl FnMut(*mut RvCall) -> RvStatus + 'static,
) -> PluginEntry {
    SCRIPTED.with(|cell| {
        *cell.borrow_mut() = ScriptedState {
            on_new: Some(Box::new(on_new)),
            on_render: Some(Box::new(on_render)),
            ..ScriptedState::default()
        };
    });
    scripted_entry
}

/// Resets [`SCRIPTED`] with `on_step` and returns [`scripted_entry`].
pub(crate) fn script_step(on_step: impl FnMut(*mut RvCall) -> RvStatus + 'static) -> PluginEntry {
    SCRIPTED.with(|cell| {
        *cell.borrow_mut() = ScriptedState {
            on_step: Some(Box::new(on_step)),
            ..ScriptedState::default()
        };
    });
    scripted_entry
}

/// Returns `(unloads, deletes, cancels, well_formed)` recorded by [`scripted_entry`].
pub(crate) fn scripted_counts() -> (usize, usize, usize, bool) {
    SCRIPTED.with(|cell| {
        let s = cell.borrow();
        (s.unloads, s.deletes, s.cancels, s.well_formed)
    })
}

/// Defines `mod $name` holding a fake entry point and its statics.
macro_rules! fake {
    ($name:ident, |$call:ident| $load:expr) => {
        $crate::fakes::fake!($name, {}, |$call| $load);
    };
    ($name:ident, { $($items:item)* }, |$call:ident| $load:expr) => {
        mod $name {
            use std::ffi::c_void;
            use std::ptr;
            use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

            use $crate::fakes::*;

            pub(super) static UNLOADS: AtomicUsize = AtomicUsize::new(0);
            pub(super) static UNLOADED: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
            pub(super) static UNLOAD_WELL_FORMED: AtomicBool = AtomicBool::new(false);
            pub(super) static UNLOAD_STATUS: AtomicUsize = AtomicUsize::new(0);
            pub(super) static LOAD_CTX: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

            $($items)*

            pub(super) extern "C" fn entry($call: *mut RvCall) -> RvStatus {
                match verb($call) {
                    RV_PLUGIN_LOAD => {
                        LOAD_CTX.store(ctx($call), Ordering::SeqCst);
                        $load
                    }
                    RV_PLUGIN_UNLOAD => {
                        UNLOADS.fetch_add(1, Ordering::SeqCst);
                        UNLOADED.store(plugin($call), Ordering::SeqCst);
                        UNLOAD_WELL_FORMED
                            .store(contract_holds($call, RV_PLUGIN_UNLOAD), Ordering::SeqCst);
                        let status =
                            describe_with(LOAD_CTX.load(Ordering::SeqCst), "acme-url", "1.0.0");
                        UNLOAD_STATUS.store(status as usize + 1, Ordering::SeqCst);
                        RV_OK
                    }
                    RV_HOST_ATTACH | RV_HOST_DETACH | RV_RUN_BEGIN | RV_RUN_END => RV_OK,
                    _ => RV_ERR_UNSUPPORTED,
                }
            }
        }
    };
}
pub(crate) use fake;

/// Defines `mod $name` holding a fake entry point whose Plugin, named
/// `fake`, inserts the one Pack [`FAKE_PACK`] and sets [`PLUGIN_TAG`].
macro_rules! pack_fake {
    (
        $name:ident,
        { $($items:item)* },
        new: |$new_call:ident| $new:expr,
        step: |$step_call:ident| $step:expr
        $(, cancel: |$cancel_call:ident| $cancel:expr)?
        $(, unload: |$unload_call:ident| $unload:expr)?
        $(, render: |$render_call:ident| $render:expr)?
    ) => {
        mod $name {
            use std::ffi::c_void;
            use std::ptr;
            use std::sync::Mutex;
            use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

            use $crate::fakes::*;

            pub(super) static UNLOADS: AtomicUsize = AtomicUsize::new(0);
            pub(super) static DELETES: AtomicUsize = AtomicUsize::new(0);
            pub(super) static DELETED: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
            pub(super) static CANCELS: AtomicUsize = AtomicUsize::new(0);
            pub(super) static CANCELED: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
            pub(super) static ORDER: Mutex<Vec<RvVerb>> = Mutex::new(Vec::new());

            $($items)*

            fn note(verb: RvVerb) {
                if let Ok(mut order) = ORDER.lock() {
                    order.push(verb);
                }
            }

            pub(super) extern "C" fn entry(call: *mut RvCall) -> RvStatus {
                match verb(call) {
                    RV_PLUGIN_LOAD => {
                        set_plugin(call, instance(PLUGIN_TAG));
                        describe(call, "fake", "1.0.0");
                        insert_pack(call, FAKE_PACK, "A fake Pack")
                    }
                    RV_PLUGIN_UNLOAD => {
                        UNLOADS.fetch_add(1, Ordering::SeqCst);
                        note(RV_PLUGIN_UNLOAD);
                        $(
                            let $unload_call = call;
                            $unload;
                        )?
                        RV_OK
                    }
                    RV_HOST_ATTACH | RV_HOST_DETACH | RV_RUN_BEGIN | RV_RUN_END => RV_OK,
                    RV_PACK_NEW => {
                        let $new_call = call;
                        $new
                    }
                    RV_PACK_DELETE => {
                        DELETES.fetch_add(1, Ordering::SeqCst);
                        DELETED.store(pack_run(call), Ordering::SeqCst);
                        note(RV_PACK_DELETE);
                        RV_OK
                    }
                    RV_PACK_RENDER => {
                        $crate::fakes::render_arm!(call $(, $render_call, $render)?)
                    }
                    RV_TOOL_CALL => {
                        let $step_call = call;
                        $step
                    }
                    RV_TOOL_CANCEL => {
                        CANCELS.fetch_add(1, Ordering::SeqCst);
                        CANCELED.store(tool_call(call), Ordering::SeqCst);
                        note(RV_TOOL_CANCEL);
                        $(
                            let $cancel_call = call;
                            $cancel;
                        )?
                        RV_OK
                    }
                    _ => RV_ERR_UNSUPPORTED,
                }
            }
        }
    };
}
pub(crate) use pack_fake;

macro_rules! render_arm {
    ($call:ident) => {
        RV_ERR_UNSUPPORTED
    };
    ($call:ident, $render_call:ident, $render:expr) => {{
        let $render_call = $call;
        $render
    }};
}
pub(crate) use render_arm;

/// Inserts the linked Plugin `entry` into `packs` with `resources`.
pub(crate) fn insert_into(
    packs: &mut PackRegistry,
    entry: PluginEntry,
    resources: &HostResources,
) -> Result<PluginInfo, Error> {
    let report = insert_plugin(packs, entry, resources);
    match report.failures().first() {
        Some(failure) => Err(failure.clone()),
        None => Ok(report
            .plugins()
            .first()
            .expect("successful load metadata")
            .clone()),
    }
}

/// Loads `entry`, which must succeed.
pub(crate) fn loaded(entry: PluginEntry) -> Arc<Plugin> {
    load_plugin(entry).expect("the Plugin loads")
}

/// Attempts a load that must fail.
pub(crate) fn failure(entry: PluginEntry) -> Error {
    load_plugin(entry).expect_err("the Plugin fails to load")
}

/// The `Reason` fact of a load failure.
pub(crate) fn reason(failure: &Error) -> Option<&str> {
    failure
        .facts
        .get(&runvil_types::ErrorFact::Reason)?
        .as_str()
}

/// Discards the load metadata, then asks the standalone factory of
/// [`FAKE_PACK`] for one run's instance.
pub(crate) fn new_pack(entry: PluginEntry) -> Result<Arc<dyn Pack>, Error> {
    let mut packs = PackRegistry::new();
    drop(insert_into(&mut packs, entry, &HostResources::new()).expect("the Plugin loads"));
    let (_info, id, factory) = packs
        .into_entries()
        .find(|(info, _, _)| info.fqn.as_ref() == FAKE_PACK)
        .expect("the Plugin inserted its Pack");
    factory.expect("the Pack is usable").new_pack(&id)
}

/// One run's instance of the Pack `entry` inserts, which must be made.
pub(crate) fn made(entry: PluginEntry) -> Arc<dyn Pack> {
    new_pack(entry).expect("the Pack instance is made")
}

/// The Plugin `entry` beside one run's instance with `resources`.
pub(crate) fn made_with(
    entry: PluginEntry,
    resources: &HostResources,
) -> (Arc<Plugin>, Arc<dyn Pack>) {
    let plugin = loaded(entry);
    let host = plugin.attach().expect("the Host attaches");
    let run = host.begin_run(resources.clone()).expect("the run begins");
    let pack = run.new_pack(FAKE_PACK).expect("the Pack instance is made");
    (plugin, pack)
}

/// A call of the fake Pack's tool `name`, for a test to lend its context.
pub(crate) fn test_call(name: &str) -> TestCall {
    TestCall::new(ToolId::parse(&format!("fake/{name}")).expect("a two-segment tool id parses"))
}

const WAIT_LIMIT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Signal {
    woken: Mutex<bool>,
    wakes: Condvar,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        *self.woken.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wakes.notify_all();
    }
}

/// Drives `future` to its output, waiting for a wake after each `Pending`.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    block_on_within(future, WAIT_LIMIT)
}

/// [`block_on`], with `limit` as the time a wake may take.
pub(crate) fn block_on_within<F: Future>(future: F, limit: Duration) -> F::Output {
    let mut future = pin!(future);
    let signal = Arc::new(Signal::default());
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        let woken = signal.woken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut woken, _timed_out) = signal
            .wakes
            .wait_timeout_while(woken, limit, |woken| !*woken)
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            std::mem::take(&mut *woken),
            "the future returned Pending and nothing woke its task within {limit:?}: a tool call \
             whose step returned RV_PENDING with no file request gets its next step only after \
             the Plugin wakes the call"
        );
    }
}

/// Counts how often it is woken, for a test that polls a future by hand.
#[derive(Default)]
pub(crate) struct Wakes(AtomicUsize);

impl Wakes {
    pub(crate) fn new() -> (Arc<Wakes>, Waker) {
        let counter = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&counter));
        (counter, waker)
    }

    pub(crate) fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Manual poll harness pairing a tool call future with a [`Wakes`] counter.
pub(crate) struct CallPoller<'a> {
    future: BoxFuture<'a, Result<ToolOutput, Error>>,
    wakes: Arc<Wakes>,
    waker: Waker,
}

impl<'a> CallPoller<'a> {
    pub(crate) fn new(pack: &'a dyn Pack, call: &'a TestCall) -> Self {
        let (woken, waker) = Wakes::new();
        Self {
            future: pack.call(call.context(), Value::Object(serde_json::Map::default())),
            wakes: woken,
            waker,
        }
    }

    pub(crate) fn over_files(
        pack: &'a dyn Pack,
        call: &'a TestCall,
        files: &'a dyn ToolFiles,
    ) -> Self {
        let (woken, waker) = Wakes::new();
        Self {
            future: pack.call(
                context_over(call, files),
                Value::Object(serde_json::Map::default()),
            ),
            wakes: woken,
            waker,
        }
    }

    #[track_caller]
    pub(crate) fn poll_pending(&mut self) {
        let mut cx = Context::from_waker(&self.waker);
        assert!(
            self.future.as_mut().poll(&mut cx).is_pending(),
            "expected tool call future to be Pending"
        );
    }

    #[track_caller]
    pub(crate) fn poll_ready(&mut self) -> Result<ToolOutput, Error> {
        let mut cx = Context::from_waker(&self.waker);
        let Poll::Ready(out) = self.future.as_mut().poll(&mut cx) else {
            panic!("expected tool call future to be Ready");
        };
        out
    }

    pub(crate) fn wakes(&self) -> usize {
        self.wakes.count()
    }
}

/// Runs `work` on a thread of its own with a 60s deadlock guard.
pub(crate) fn unblocked<T: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _sent = done.send(work());
    });
    match finished.recv_timeout(WAIT_LIMIT) {
        Ok(output) => {
            worker.join().expect("the worker thread finishes");
            output
        }
        Err(RecvTimeoutError::Timeout) => panic!(
            "{what} did not return within {WAIT_LIMIT:?}: a call into the loader blocks like \
             this when the loader holds a lock of its own across a call into a Plugin that wakes \
             a call on the same thread"
        ),
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{what} ended without a result"),
        },
    }
}

/// Runs one call of the tool `name` on `pack` with `args` to its end.
pub(crate) fn call_tool(pack: &dyn Pack, name: &str, args: Value) -> Result<ToolOutput, Error> {
    let call = test_call(name);
    block_on(pack.call(call.context(), args))
}

/// `size_of::<T>()` as a contract struct's `u32` size field.
pub(crate) fn size_u32<T>() -> u32 {
    u32::try_from(size_of::<T>()).unwrap_or(0)
}

/// The common prefix only: some argument structs are shorter than RvLoadArgs.
#[repr(C)]
struct ArgsPrefix {
    size: u32,
    reserved: u32,
    ctx: *mut c_void,
}

/// Whether `call` supplies the fields the contract gives `verb`.
pub(crate) fn contract_holds(call: *mut RvCall, verb: RvVerb) -> bool {
    // SAFETY: `call` is the loader's live `RvCall` and `host` is the static table.
    let (call, table) = unsafe { (&*call, &*(*call).host) };
    let has_plugin = verb != RV_PLUGIN_LOAD;
    let has_pack = matches!(
        verb,
        RV_PACK_DELETE
            | RV_PACK_RENDER
            | RV_PACK_OBSERVE_REPLAY
            | RV_PACK_OPEN
            | RV_TOOL_CALL
            | RV_TOOL_CANCEL
    );
    let args_size = match verb {
        RV_PLUGIN_LOAD => Some(size_u32::<RvLoadArgs>()),
        RV_HOST_ATTACH => Some(size_u32::<RvAttachArgs>()),
        RV_RUN_BEGIN => Some(size_u32::<RvRunBeginArgs>()),
        RV_PACK_NEW => Some(size_u32::<RvPackNewArgs>()),
        RV_PACK_HELP => Some(size_u32::<RvPackHelpArgs>()),
        RV_PACK_OPEN => Some(size_u32::<RvPackOpenArgs>()),
        RV_PACK_RENDER => Some(size_u32::<RvPackRenderArgs>()),
        RV_PACK_OBSERVE_REPLAY => Some(size_u32::<RvPackObserveReplayArgs>()),
        RV_TOOL_CALL => Some(size_u32::<RvToolCallArgs>()),
        _ => None,
    };
    let args_hold = match args_size {
        Some(size) if !call.args.is_null() => {
            // SAFETY: each arguments struct begins with `(size, u32, ctx)`.
            let args = unsafe { &*call.args.cast::<ArgsPrefix>() };
            let second_field_holds = if matches!(verb, RV_TOOL_CALL | RV_PACK_OBSERVE_REPLAY) {
                matches!(args.reserved, RV_CALLER_MODEL | RV_CALLER_SCRIPT)
            } else {
                args.reserved == 0
            };
            args.size == size && second_field_holds && !args.ctx.is_null()
        }
        Some(_) => false,
        None => call.args.is_null(),
    };
    call.size == size_u32::<RvCall>()
        && call.verb == verb
        && ptr::eq(call.host, &raw const HOST)
        && call.plugin.is_null() != has_plugin
        && (has_pack || matches!(verb, RV_PACK_NEW | RV_RUN_END) || call.plugin_run.is_null())
        && (has_pack
            || matches!(
                verb,
                RV_PACK_NEW | RV_RUN_BEGIN | RV_RUN_END | RV_HOST_DETACH
            )
            || call.plugin_host.is_null())
        && (has_pack || call.pack_run.is_null())
        && (matches!(verb, RV_TOOL_CALL | RV_TOOL_CANCEL) || call.tool_call.is_null())
        && args_hold
        && table.size == size_u32::<RvHost>()
        && table.api_major == 0
        && table.api_minor == 14
        && table.reserved == 0
}

pub(crate) fn verb(call: *mut RvCall) -> RvVerb {
    // SAFETY: as in `contract_holds`.
    unsafe { (*call).verb }
}

pub(crate) fn plugin(call: *mut RvCall) -> *mut c_void {
    // SAFETY: as in `contract_holds`.
    unsafe { (*call).plugin }
}

pub(crate) fn set_plugin(call: *mut RvCall, plugin: *mut c_void) {
    // SAFETY: as in `contract_holds`, and nothing else reads `call` meanwhile.
    unsafe { (*call).plugin = plugin };
}

pub(crate) fn pack_run(call: *mut RvCall) -> *mut c_void {
    // SAFETY: as in `contract_holds`.
    unsafe { (*call).pack_run }
}

pub(crate) fn set_pack_run(call: *mut RvCall, pack_run: *mut c_void) {
    // SAFETY: as in `set_plugin`.
    unsafe { (*call).pack_run = pack_run };
}

pub(crate) fn tool_call(call: *mut RvCall) -> *mut c_void {
    // SAFETY: as in `contract_holds`.
    unsafe { (*call).tool_call }
}

pub(crate) fn set_tool_call(call: *mut RvCall, state: *mut c_void) {
    // SAFETY: as in `set_plugin`.
    unsafe { (*call).tool_call = state };
}

pub(crate) fn instance(tag: usize) -> *mut c_void {
    ptr::without_provenance_mut(tag)
}

pub(crate) fn pack_args<'call>(call: *mut RvCall) -> &'call RvPackNewArgs {
    // SAFETY: an `RV_PACK_NEW` call's `args` is a live `RvPackNewArgs`.
    unsafe { &*(*call).args.cast::<RvPackNewArgs>() }
}

pub(crate) fn render_args<'call>(call: *mut RvCall) -> &'call RvPackRenderArgs {
    // SAFETY: an `RV_PACK_RENDER` call's `args` is a live `RvPackRenderArgs`.
    unsafe { &*(*call).args.cast::<RvPackRenderArgs>() }
}

pub(crate) fn step_args<'call>(call: *mut RvCall) -> &'call RvToolCallArgs {
    // SAFETY: an `RV_TOOL_CALL` step's `args` is a live `RvToolCallArgs`.
    unsafe { &*(*call).args.cast::<RvToolCallArgs>() }
}

/// The `ctx` of any call that carries an `args` struct.
pub(crate) fn ctx(call: *mut RvCall) -> *mut c_void {
    // SAFETY: every `Rv*Args` struct starts with `(size, reserved, ctx)`.
    unsafe { (*(*call).args.cast::<ArgsPrefix>()).ctx }
}

pub(crate) fn wake_through(waker: RvWaker) {
    // SAFETY: `waker` was lent by the loader to a loaded Plugin.
    unsafe { (waker.wake)(waker.ctx) };
}

pub(crate) fn wake_call(call: *mut RvCall) {
    wake_through(step_args(call).waker);
}

pub(crate) struct Kept(Mutex<Option<Lent>>);

#[derive(Clone, Copy)]
struct Lent(RvWaker);

// SAFETY: `RvWaker` may be invoked on any thread until `RV_PLUGIN_UNLOAD` returns.
unsafe impl Send for Lent {}

impl Kept {
    pub(crate) const fn new() -> Kept {
        Kept(Mutex::new(None))
    }

    pub(crate) fn keep(&self, call: *mut RvCall) {
        let lent = Lent(step_args(call).waker);
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(lent);
    }

    pub(crate) fn ctx(&self) -> *mut c_void {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(ptr::null_mut(), |lent| lent.0.ctx)
    }

    pub(crate) fn wake(&self) -> bool {
        let kept = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.map(|lent| wake_through(lent.0)).is_some()
    }
}

pub(crate) fn rv_str(text: &str) -> RvStr {
    RvStr {
        ptr: text.as_ptr().cast(),
        len: text.len(),
    }
}

pub(crate) fn rv_str_bytes(bytes: &[u8]) -> RvStr {
    RvStr {
        ptr: bytes.as_ptr().cast(),
        len: bytes.len(),
    }
}

pub(crate) fn text(s: RvStr) -> String {
    if s.len == 0 {
        return String::new();
    }
    // SAFETY: the loader lends valid strings for their length during the call.
    let bytes = unsafe { slice::from_raw_parts(s.ptr.cast::<u8>(), s.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn info(name: RvStr, version: RvStr) -> RvPluginInfo {
    RvPluginInfo {
        size: size_u32::<RvPluginInfo>(),
        reserved: 0,
        name,
        version,
    }
}

pub(crate) fn describe_as(
    args_from: *mut RvCall,
    as_ctx: *mut c_void,
    info: *const RvPluginInfo,
) -> RvStatus {
    // SAFETY: `describe_plugin` validates `as_ctx` and `info` before reading.
    unsafe { ((*(*args_from).args.cast::<RvLoadArgs>()).describe_plugin)(as_ctx, info) }
}

pub(crate) fn describe_info(call: *mut RvCall, info: &RvPluginInfo) -> RvStatus {
    describe_as(call, ctx(call), &raw const *info)
}

pub(crate) fn describe(call: *mut RvCall, name: &str, version: &str) -> RvStatus {
    describe_info(call, &info(rv_str(name), rv_str(version)))
}

pub(crate) fn describe_with(ctx: *mut c_void, name: &str, version: &str) -> RvStatus {
    let info = info(rv_str(name), rv_str(version));
    // SAFETY: `info` is live, and `describe_plugin` validates `ctx` first.
    unsafe { plugin::describe_plugin(ctx, &raw const info) }
}

/// Calls the open call's `refuse` callback with `as_ctx` and `reason`.
pub(crate) fn refuse_as(call: *mut RvCall, as_ctx: *mut c_void, reason: RvStr) -> RvStatus {
    // SAFETY: `reason` outlives the call, and `refuse` validates `as_ctx` first.
    unsafe {
        match verb(call) {
            RV_PLUGIN_LOAD => ((*(*call).args.cast::<RvLoadArgs>()).refuse)(as_ctx, reason),
            RV_HOST_ATTACH => ((*(*call).args.cast::<RvAttachArgs>()).refuse)(as_ctx, reason),
            RV_RUN_BEGIN => ((*(*call).args.cast::<RvRunBeginArgs>()).refuse)(as_ctx, reason),
            RV_PACK_HELP => ((*(*call).args.cast::<RvPackHelpArgs>()).refuse)(as_ctx, reason),
            RV_PACK_NEW => (pack_args(call).refuse)(as_ctx, reason),
            RV_PACK_RENDER => (render_args(call).refuse)(as_ctx, reason),
            RV_PACK_OBSERVE_REPLAY => {
                ((*(*call).args.cast::<RvPackObserveReplayArgs>()).refuse)(as_ctx, reason)
            }
            _ => RV_ERR_MISUSE,
        }
    }
}

/// Refuses the open call.
pub(crate) fn refuse(call: *mut RvCall, reason: &str) -> RvStatus {
    refuse_as(call, ctx(call), rv_str(reason))
}

pub(crate) fn pack_info(name: RvStr, description: RvStr) -> RvPackInfo {
    RvPackInfo {
        size: size_u32::<RvPackInfo>(),
        reserved: 0,
        name,
        description,
        lua_prelude: RvStr {
            ptr: ptr::null(),
            len: 0,
        },
    }
}

pub(crate) fn insert_pack_info(call: *mut RvCall, info: *const RvPackInfo) -> RvStatus {
    // SAFETY: `insert_pack` validates `ctx` and `info` before reading.
    unsafe { ((*(*call).args.cast::<RvLoadArgs>()).insert_pack)(ctx(call), info) }
}

pub(crate) fn insert_pack(call: *mut RvCall, name: &str, description: &str) -> RvStatus {
    let info = pack_info(rv_str(name), rv_str(description));
    insert_pack_info(call, &raw const info)
}

/// Builds an `RvToolInfo` over `json` (`&str` kept alive by the caller).
pub(crate) fn tool_info_json(json: &str) -> RvToolInfo {
    RvToolInfo {
        size: size_u32::<RvToolInfo>(),
        reserved: 0,
        json: rv_str(json),
    }
}

/// Formats a default fake tool JSON string for `name`.
pub(crate) fn default_tool_json(name: &str) -> String {
    json!({
        "name": name,
        "description": "A fake tool.",
        "input_schema": { "type": "object", "properties": {} }
    })
    .to_string()
}

/// Calls `add_tool` on a Pack creation, render or help query with `as_ctx`.
pub(crate) fn add_tool_as(
    call: *mut RvCall,
    as_ctx: *mut c_void,
    info: *const RvToolInfo,
) -> RvStatus {
    // SAFETY: `add_tool` validates `as_ctx` and `info` before reading through them.
    unsafe {
        match verb(call) {
            RV_PACK_NEW => (pack_args(call).add_tool)(as_ctx, info),
            RV_PACK_HELP => ((*(*call).args.cast::<RvPackHelpArgs>()).add_tool)(as_ctx, info),
            RV_PACK_RENDER => (render_args(call).add_tool)(as_ctx, info),
            _ => RV_ERR_MISUSE,
        }
    }
}

pub(crate) fn add_tool_info(call: *mut RvCall, info: &RvToolInfo) -> RvStatus {
    add_tool_as(call, ctx(call), &raw const *info)
}

pub(crate) fn add_tool_str(call: *mut RvCall, json: &str) -> RvStatus {
    add_tool_info(call, &tool_info_json(json))
}

pub(crate) fn add_tool_data(call: *mut RvCall, tool: &ToolDescriptor) -> RvStatus {
    let encoded = serde_json::to_string(tool).expect("fake tool descriptor serializes");
    add_tool_str(call, &encoded)
}

pub(crate) fn add_tool(call: *mut RvCall, name: &str) -> RvStatus {
    let encoded = default_tool_json(name);
    add_tool_str(call, &encoded)
}

/// Owned test fixture for an `RvToolInfo` call, keeping its JSON text alive
/// across `add_fake_tool`.
#[derive(Clone, Debug)]
pub(crate) struct FakeToolInfo {
    pub(crate) size: u32,
    pub(crate) reserved: u32,
    pub(crate) json: String,
    pub(crate) raw_json: Option<RvStr>,
}

impl FakeToolInfo {
    fn from_json(json: impl Into<String>) -> Self {
        Self {
            size: size_u32::<RvToolInfo>(),
            reserved: 0,
            json: json.into(),
            raw_json: None,
        }
    }
}

pub(crate) fn add_fake_tool(call: *mut RvCall, fake: &FakeToolInfo) -> RvStatus {
    let info = RvToolInfo {
        size: fake.size,
        reserved: fake.reserved,
        json: fake.raw_json.unwrap_or_else(|| rv_str(&fake.json)),
    };
    add_tool_info(call, &info)
}

/// Shared invalid `RvToolInfo` cases tested against both `RV_PACK_NEW` and `RV_PACK_RENDER`.
pub(crate) fn bad_tool_info_cases() -> Vec<(&'static str, FakeToolInfo, &'static str)> {
    static NAME_65: LazyLock<String> = LazyLock::new(|| "a".repeat(65));
    static WIRE_65: LazyLock<String> = LazyLock::new(|| "A".repeat(65));
    static DESC_65537: LazyLock<String> = LazyLock::new(|| "d".repeat(65537));
    static JSON_OVER_MAX: LazyLock<String> = LazyLock::new(|| " ".repeat(RV_MAX_TOOL_JSON + 1));
    const BAD_TOOL_NAME: &str = "the tool's name is not one name segment, such as `fetch`";
    const BAD_WIRE_NAME: &str = "the tool's wire name must start with an ASCII letter and hold \
                                 only ASCII letters, digits, `_`, and `-`";

    let with_json = |value: Value| FakeToolInfo::from_json(value.to_string());
    let base = || {
        json!({
            "name": "fetch",
            "description": "A fake tool.",
            "input_schema": { "type": "object", "properties": {} }
        })
    };

    vec![
        (
            "two-segment name",
            FakeToolInfo::from_json(default_tool_json("web/fetch")),
            BAD_TOOL_NAME,
        ),
        (
            "empty name",
            FakeToolInfo::from_json(default_tool_json("")),
            BAD_TOOL_NAME,
        ),
        (
            "name over 64 bytes",
            FakeToolInfo::from_json(default_tool_json(&NAME_65)),
            "the tool's name is longer than 64 bytes",
        ),
        (
            "empty wire name",
            {
                let mut v = base();
                v["wire_name"] = json!("");
                with_json(v)
            },
            BAD_WIRE_NAME,
        ),
        (
            "wire name with slash",
            {
                let mut v = base();
                v["wire_name"] = json!("web/fetch");
                with_json(v)
            },
            BAD_WIRE_NAME,
        ),
        (
            "wire name starting with digit",
            {
                let mut v = base();
                v["wire_name"] = json!("0_fetch");
                with_json(v)
            },
            BAD_WIRE_NAME,
        ),
        (
            "wire name starting with underscore",
            {
                let mut v = base();
                v["wire_name"] = json!("_fetch");
                with_json(v)
            },
            BAD_WIRE_NAME,
        ),
        (
            "wire name starting with hyphen",
            {
                let mut v = base();
                v["wire_name"] = json!("-fetch");
                with_json(v)
            },
            BAD_WIRE_NAME,
        ),
        (
            "wire name over 64 bytes",
            {
                let mut v = base();
                v["wire_name"] = json!(&*WIRE_65);
                with_json(v)
            },
            "the tool's wire name is longer than 64 bytes",
        ),
        (
            "empty description",
            {
                let mut v = base();
                v["description"] = json!("");
                with_json(v)
            },
            "the tool's description is empty",
        ),
        (
            "description over 65536 bytes",
            {
                let mut v = base();
                v["description"] = json!(&*DESC_65537);
                with_json(v)
            },
            "the tool's description is longer than 65536 bytes",
        ),
        (
            "invalid json",
            FakeToolInfo::from_json("{"),
            "the tool's info is not valid ToolInfo JSON",
        ),
        (
            "input_schema not object",
            {
                let mut v = base();
                v["input_schema"] = json!([]);
                with_json(v)
            },
            "the tool's input schema is not a JSON object",
        ),
        (
            "output_schema not object",
            {
                let mut v = base();
                v["output_schema"] = json!("scalar");
                with_json(v)
            },
            "the tool's output schema is not a JSON object",
        ),
        (
            "json over 262144 bytes",
            FakeToolInfo::from_json(JSON_OVER_MAX.clone()),
            "the tool's JSON is longer than 262144 bytes",
        ),
        (
            "re-expanded scientific notation over 262144 bytes",
            {
                let items = std::iter::repeat_n("1e15", 15_000)
                    .collect::<Vec<_>>()
                    .join(",");
                let raw = format!(
                    r#"{{"name":"fetch","description":"A fake tool.","input_schema":{{"type":"object","enum":[{items}]}}}}"#
                );
                assert!(raw.len() < RV_MAX_TOOL_JSON);
                FakeToolInfo::from_json(raw)
            },
            "the tool's JSON is longer than 262144 bytes",
        ),
        (
            "json null with nonzero len",
            FakeToolInfo {
                raw_json: Some(RvStr {
                    ptr: ptr::null(),
                    len: 4,
                }),
                ..FakeToolInfo::from_json("")
            },
            "the tool's JSON has a NULL pointer and a nonzero length",
        ),
        (
            "json not utf8",
            FakeToolInfo {
                raw_json: Some(rv_str_bytes(&[0xff, 0xfe])),
                ..FakeToolInfo::from_json("")
            },
            "the tool's JSON is not UTF-8",
        ),
        (
            "short RvToolInfo size",
            FakeToolInfo {
                size: 23,
                ..FakeToolInfo::from_json(default_tool_json("fetch"))
            },
            "the info's size is shorter than RvToolInfo",
        ),
        (
            "nonzero reserved field",
            FakeToolInfo {
                reserved: 1,
                ..FakeToolInfo::from_json(default_tool_json("fetch"))
            },
            "the info's reserved field is not zero",
        ),
    ]
}

pub(crate) fn offered_tools(call: *mut RvCall) -> Vec<ToolDescriptor> {
    let args = render_args(call);
    if args.offered_len == 0 {
        return Vec::new();
    }
    // SAFETY: the loader lends `offered_len` readable values at `offered`.
    let infos = unsafe { slice::from_raw_parts(args.offered, args.offered_len) };
    infos
        .iter()
        .map(|info| {
            assert_eq!(info.size, size_u32::<RvToolInfo>());
            assert_eq!(info.reserved, 0);
            serde_json::from_str::<ToolDescriptor>(&text(info.json))
                .expect("the loader lends valid ToolInfo JSON")
        })
        .collect()
}

pub(crate) fn list_as_offered(call: *mut RvCall, tool: &ToolDescriptor) -> RvStatus {
    add_tool_data(call, tool)
}

pub(crate) fn result(kind: RvResultKind, text: RvStr) -> RvToolResult {
    RvToolResult {
        size: size_u32::<RvToolResult>(),
        kind,
        text,
    }
}

pub(crate) fn finish_as(
    call: *mut RvCall,
    as_ctx: *mut c_void,
    result: *const RvToolResult,
) -> RvStatus {
    // SAFETY: `finish` validates `as_ctx` and `result` before reading through them.
    unsafe { (step_args(call).finish)(as_ctx, result) }
}

pub(crate) fn finish_result(call: *mut RvCall, result: &RvToolResult) -> RvStatus {
    finish_as(call, ctx(call), &raw const *result)
}

pub(crate) fn finish(call: *mut RvCall, kind: RvResultKind, text: &str) -> RvStatus {
    finish_result(call, &result(kind, rv_str(text)))
}

pub(crate) fn rv_bytes(bytes: &[u8]) -> RvBytes {
    RvBytes {
        ptr: bytes.as_ptr(),
        len: bytes.len(),
    }
}

/// A file operation requested through a tool call step's C callbacks.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FileReq<'a> {
    Stat(&'a str),
    List(&'a str),
    Read(&'a str, u64, u64),
    Write(&'a str, &'a [u8]),
    Append(&'a str, &'a [u8]),
    Mkdir(&'a str, u32),
    Remove(&'a str, u32),
    Rename(&'a str, &'a str),
    Copy(&'a str, &'a str),
}

/// The parsed value inside a step's lent [`RvFileAnswer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileReply {
    Stat(u32, u64),
    List(Vec<(String, u32, u64)>),
    Bytes(Vec<u8>),
    Unit,
}

/// Invokes the C file callback corresponding to `req` on `call`.
pub(crate) fn ask_file(call: *mut RvCall, req: FileReq<'_>) -> RvStatus {
    let a = step_args(call);
    // SAFETY: `a.ctx` is the open step's `ctx`, and borrowed slices outlive the call.
    unsafe {
        match req {
            FileReq::Stat(p) => (a.file_stat)(a.ctx, rv_str(p)),
            FileReq::List(p) => (a.file_list)(a.ctx, rv_str(p)),
            FileReq::Read(p, off, len) => (a.file_read)(a.ctx, rv_str(p), off, len),
            FileReq::Write(p, b) => (a.file_write)(a.ctx, rv_str(p), rv_bytes(b)),
            FileReq::Append(p, b) => (a.file_append)(a.ctx, rv_str(p), rv_bytes(b)),
            FileReq::Mkdir(p, rec) => (a.file_mkdir)(a.ctx, rv_str(p), rec),
            FileReq::Remove(p, rec) => (a.file_remove)(a.ctx, rv_str(p), rec),
            FileReq::Rename(from, to) => (a.file_rename)(a.ctx, rv_str(from), rv_str(to)),
            FileReq::Copy(from, to) => (a.file_copy)(a.ctx, rv_str(from), rv_str(to)),
        }
    }
}

pub(crate) type Answered<T> = Option<Result<T, (u32, String)>>;

pub(crate) fn lent<'call>(call: *mut RvCall) -> Option<&'call RvFileAnswer> {
    // SAFETY: the loader keeps `answer` valid until the step returns.
    unsafe { step_args(call).answer.as_ref() }
}

/// Reads the answer lent to `call` for `req`, or `None` when no answer was lent.
pub(crate) fn file_answer(call: *mut RvCall, req: FileReq<'_>) -> Answered<FileReply> {
    let answer = lent(call)?;
    if answer.status != RV_OK {
        return Some(Err((answer.error.kind, text(answer.error.text))));
    }
    let reply = match req {
        FileReq::Stat(_) => FileReply::Stat(answer.stat.file_type, answer.stat.len),
        FileReq::List(_) => {
            let entries = if answer.entries.len == 0 {
                Vec::new()
            } else {
                // SAFETY: the loader keeps entries and their names valid until the step returns.
                let listed =
                    unsafe { slice::from_raw_parts(answer.entries.ptr, answer.entries.len) };
                listed
                    .iter()
                    .map(|entry| (text(entry.name), entry.stat.file_type, entry.stat.len))
                    .collect()
            };
            FileReply::List(entries)
        }
        FileReq::Read(..) => {
            let bytes = if answer.bytes.len == 0 {
                Vec::new()
            } else {
                // SAFETY: the loader keeps bytes valid until the step returns.
                unsafe { slice::from_raw_parts(answer.bytes.ptr, answer.bytes.len) }.to_vec()
            };
            FileReply::Bytes(bytes)
        }
        FileReq::Write(..)
        | FileReq::Append(..)
        | FileReq::Mkdir(..)
        | FileReq::Remove(..)
        | FileReq::Rename(..)
        | FileReq::Copy(..) => FileReply::Unit,
    };
    Some(Ok(reply))
}

pub(crate) fn seeded_call(name: &str, files: &[(&str, &str)]) -> TestCall {
    let call = test_call(name);
    for (path, text) in files {
        let write = VfsOp::Write {
            path: (*path).to_owned(),
            contents: text.as_bytes().to_vec(),
        };
        block_on(call.context().files().request(write)).expect("a seeded file is written");
    }
    call
}

pub(crate) fn context_over<'a>(call: &'a TestCall, files: &'a dyn ToolFiles) -> ToolContext<'a> {
    let lent = call.context();
    let cx = ToolContext::new(lent.tool(), lent.origin(), files);
    match lent.model() {
        Some(model) => cx.with_model(model).expect("same origin and model"),
        None => cx,
    }
}

pub(crate) fn text_at(call: &TestCall, path: &str) -> Result<String, VfsError> {
    let read = VfsOp::Read {
        path: path.to_owned(),
        start: None,
        end: None,
    };
    match block_on(call.context().files().request(read))? {
        VfsOutcome::Text(text) => Ok(text),
        other => panic!("a read answered {other:?}"),
    }
}

#[derive(Default)]
pub(crate) struct HeldFiles {
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    asked: Vec<VfsOp>,
    outcomes: Vec<Option<Result<VfsOutcome, VfsError>>>,
    wakers: Vec<Option<Waker>>,
}

impl HeldFiles {
    pub(crate) fn asked(&self) -> Vec<VfsOp> {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .asked
            .clone()
    }

    pub(crate) fn answer(&self, index: usize, outcome: Result<VfsOutcome, VfsError>) {
        let waker = {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            held.outcomes[index] = Some(outcome);
            held.wakers[index].take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl ToolFiles for HeldFiles {
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>> {
        let mut unsent = Some(op);
        let mut index = 0;
        Box::pin(poll_fn(move |cx| {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(op) = unsent.take() {
                index = held.asked.len();
                held.asked.push(op);
                held.outcomes.push(None);
                held.wakers.push(None);
            }
            if let Some(outcome) = held.outcomes[index].take() {
                return Poll::Ready(outcome);
            }
            held.wakers[index] = Some(cx.waker().clone());
            Poll::Pending
        }))
    }
}
