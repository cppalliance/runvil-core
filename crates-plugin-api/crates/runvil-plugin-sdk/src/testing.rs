//! A fake Host for a Plugin crate's own tests. It speaks the C contract to
//! a [`Plugin`]'s entry point and checks every call the Plugin makes back
//! as the Harness does, so a test that passes here loads there.
//!
//! [`load`] sends `RV_PLUGIN_LOAD` and returns the [`Loaded`] Plugin.
//! [`Loaded::pack_help`], [`Loaded::pack_tools`] and [`Loaded::tool_help`]
//! query the load directly. Use [`Loaded::attach_host`] for each Host,
//! [`Attachment::begin_run`] for each execution and [`Run::new_pack`]
//! for each Pack it uses. [`Loaded::new_pack`] creates a private Host
//! and run for one Pack. [`PackRun::call`] runs one tool call to its end.
//! Each child keeps its parents alive through its own teardown.
//!
//! ```text
//! let loaded = testing::load::<Acme>().unwrap();
//! let pack = loaded.new_pack("acme/url").unwrap();
//! let output = pack.call("fetch", r#"{"url":"https://example.com"}"#).unwrap();
//! ```
//!
//! A tool that reads or changes files works on a [`Files`] tree, which
//! [`PackRun::with_files`] gives the run. Every call of the run works on
//! the one tree, and [`PackRun::files`] lends it back, so a test reads
//! what a call left there:
//!
//! ```text
//! let files = Files::new().file("/notes/a.md", "one\ntwo\n");
//! let pack = loaded.new_pack("acme/notes").unwrap().with_files(files);
//! pack.call("save", r#"{"path":"/notes/b.md","text":"three\n"}"#).unwrap();
//! assert_eq!(pack.files().read("/notes/b.md", 0, u64::MAX), Ok(b"three\n".to_vec()));
//! ```
//!
//! The fake Host performs a file request on that tree when the step that
//! made it has returned, and lends the call's next step the answer. So
//! the change of a call that is dropped between those two steps has
//! happened.
//!
//! A step that returns `RV_PENDING` parks its call, as it does in the
//! Harness. [`PackRun::call`] sends the next step once the Plugin has
//! woken the call, or at once when the step made a file or permission request, and
//! [`Call::wait`] is that wait for a test that sends each step itself. A
//! call that nothing wakes fails its test after 60 seconds, with a
//! sentence that says so, and does not hang it.
//!
//! A Pack that renders is tested with [`PackRun::render`], which sends
//! `RV_PACK_RENDER` with the tools a section offered and returns the tools
//! the model is shown. It checks each tool as `RV_PACK_NEW` checks one, and
//! then the render as a whole: a catalog tool keeps its offered
//! `input_schema`, compared as JSON; a tool of the instance that the
//! section did not offer is not listed; and no two tools show one wire
//! name. A broken rule is a [`Failure::Rejected`] that names the tool. A
//! model-facing tool that the render listed is called with [`PackRun::call`]
//! under that name.
//!
//! Every call is lent a caller, a section, an entry, a model, and the
//! Host's resources. By default a call is from [`Caller::Model`], in the
//! section `"Test"` with the entry `"0.0"` and no model, and [`Call`] has
//! [`with_caller`](Call::with_caller), [`with_section`](Call::with_section),
//! [`with_entry`](Call::with_entry), and [`with_model`](Call::with_model)
//! to set others before [`Call::run`] or the first [`Call::step`]. The
//! resources are `{}` unless [`PackRun::with_resources`] gives the run
//! another:
//!
//! ```text
//! let resources = r#"{"acme/search":{"url":"http://127.0.0.1:9/search"}}"#;
//! let pack = loaded.new_pack("acme/url").unwrap().with_resources(resources);
//! ```
//!
//! A Plugin crate enables it from `[dev-dependencies]` only:
//!
//! ```text
//! [dev-dependencies]
//! runvil-plugin-sdk = { git = "...", tag = "...", features = ["test-support"] }
//! ```

mod call;
mod file;
#[cfg(test)]
mod fixture;
mod json;
mod load;
mod pack;
#[cfg(test)]
mod preparation;
mod render;
mod replay;
mod scope;
mod session;
mod tree;
mod wake;

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::{mem, ptr};

use runvil_plugin_sys::{
    PluginEntry, RV_API_MAJOR, RV_API_MINOR, RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_ERR_UNSUPPORTED,
    RV_OK, RV_PACK_DELETE, RV_PACK_HELP, RV_PACK_NEW, RV_PENDING, RV_PERMISSION_ALLOW_ONCE,
    RV_PERMISSION_DENY, RV_PERMISSION_NONE, RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD, RV_TOOL_CALL,
    RV_TOOL_CANCEL, RvCall, RvHost, RvLoadArgs, RvPackHelpArgs, RvPackNewArgs, RvStatus,
    RvToolCallArgs,
};

pub use self::scope::{Attachment, Run};
use self::session::{Described, Session, Verb};
pub use self::tree::Files;
use self::wake::WakerCell;
use crate::entry::{rv_str, size_field};
use crate::tool::Resources;
use crate::{Caller, PermissionRequest, Plugin, ToolError, ToolInfo, ToolOutput, entry};

/// The fake Host's response to one review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Proceed under the existing access policy.
    AllowOnce,
    /// Stop before attempting the operation.
    Deny,
}

type Reviewer = dyn Fn(&PermissionRequest) -> Decision + Send + Sync;
type Output = dyn Fn(&str) + Send + Sync;

#[derive(Default)]
struct Callbacks {
    approval: Option<Box<Reviewer>>,
    output: Option<Box<Output>>,
}

impl std::fmt::Debug for Callbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callbacks").finish_non_exhaustive()
    }
}

/// How a tool call ended: its output, or its failure.
pub type ToolResult = Result<ToolOutput, ToolError>;

/// How long [`Call::wait`] waits for a wake. A wake that is coming comes
/// far sooner in a test, so one that has not come by then is missing.
const WAIT_LIMIT: Duration = Duration::from_secs(60);

/// Loads the Plugin `P` through [`entry::<P>`](entry), as the Harness
/// loads a Plugin a Host hands it.
///
/// # Errors
/// Returns the [`Failure`] the Harness would report.
pub fn load<P: Plugin>() -> Result<Loaded, Failure> {
    // SAFETY: `entry::<P>` follows the C contract and never unwinds.
    unsafe { load_entry(entry::<P>) }
}

/// Loads the Plugin behind `entry`, such as one written against
/// [`sys`](crate::sys) directly.
///
/// # Safety
/// `entry` must follow the C contract and must not unwind.
///
/// # Errors
/// Returns the [`Failure`] the Harness would report, checked in the
/// Harness's order: a refusal, then a misuse, then a status other than
/// `RV_OK`, then a missing description.
pub unsafe fn load_entry(entry: PluginEntry) -> Result<Loaded, Failure> {
    // SAFETY: the caller supplies a conforming entry.
    unsafe { load_configured(entry, "{}") }
}

/// Load using the same startup resources as a production Host.
/// # Errors
/// Returns the load refusal or protocol failure.
pub fn load_with<P: Plugin>(resources: &str) -> Result<Loaded, Failure> {
    // SAFETY: the SDK supplies a conforming entry.
    unsafe { load_configured(entry::<P>, resources) }
}

/// # Safety
/// The entry follows the contract and cannot unwind.
unsafe fn load_configured(entry: PluginEntry, resources: &str) -> Result<Loaded, Failure> {
    let mut call = RvCall {
        resources: rv_str(resources),
        ..new_call(RV_PLUGIN_LOAD, ptr::null_mut())
    };
    let (status, mut session) = session::open(Verb::Load, |ctx| {
        let args = RvLoadArgs {
            size: size_field::<RvLoadArgs>(),
            reserved: 0,
            ctx,
            refuse: load::refuse,
            describe_plugin: load::describe_plugin,
            insert_pack: load::insert_pack,
            reserved_credentials: runvil_plugin_sys::RvStr {
                ptr: ptr::null(),
                len: 0,
            },
        };
        call.args = (&raw const args).cast();
        // SAFETY: the caller guarantees `entry` follows the contract, and
        // `call` and `args` are live structs that nothing else uses.
        unsafe { entry(&raw mut call) }
    });
    session.rejection(status)?;
    let Some(Described { name, version }) = session.described.take() else {
        return Err(Failure::Undescribed);
    };
    Ok(Loaded {
        entry,
        plugin: call.plugin,
        name,
        version,
        packs: mem::take(&mut session.packs),
        _session: session,
        wakers: RefCell::new(Vec::new()),
        unloaded: false,
    })
}

/// A loaded Plugin. Dropping it sends `RV_PLUGIN_UNLOAD`, as
/// [`Loaded::unload`] does.
#[derive(Debug)]
pub struct Loaded {
    entry: PluginEntry,
    plugin: *mut c_void,
    name: String,
    version: String,
    packs: Vec<InsertedPack>,
    /// What the load's `ctx` points at, kept until the Plugin is unloaded,
    /// as the contract requires of a Host.
    _session: Box<Session>,
    /// What the waker of each tool call so far points at, kept until the
    /// Plugin is unloaded, as the contract requires of a Host. So a wake
    /// that comes after its call ended, from any thread, reaches live
    /// memory.
    wakers: RefCell<Vec<Arc<WakerCell>>>,
    unloaded: bool,
}

impl Loaded {
    /// The name the Plugin described itself with.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The version the Plugin described itself with.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The Packs the Plugin inserted as it loaded, in order.
    #[must_use]
    pub fn packs(&self) -> &[InsertedPack] {
        &self.packs
    }

    /// Attaches a private Host and begins one execution for `pack`.
    /// Use [`Run::new_pack`] to share a run between Packs.
    ///
    /// # Errors
    /// Returns the [`Failure`] the Harness would report, checked in the
    /// Harness's order: a refusal, then a misuse, then a status other than
    /// `RV_OK`. A rejected call gets no `RV_PACK_DELETE`.
    ///
    /// # Panics
    /// Panics when the Plugin inserted no Pack named `pack`, which the
    /// Harness never asks for.
    pub fn new_pack(&self, pack: &str) -> Result<PackRun<'_>, Failure> {
        self.attach_host()?.begin_run()?.new_pack(pack)
    }
}

impl<'a> Run<'a> {
    /// Makes one instance of `pack` in this execution.
    ///
    /// # Errors
    /// Returns the Plugin's refusal, misuse or unexpected status.
    ///
    /// # Panics
    /// Panics when the Plugin inserted no Pack named `pack`.
    pub fn new_pack(self: &Rc<Self>, pack: &str) -> Result<PackRun<'a>, Failure> {
        self.new_pack_with(pack, "{}")
    }

    /// Makes one instance of `pack` in this execution with `resources` lent
    /// to creation and every preparation poll.
    ///
    /// # Errors
    /// Returns the Plugin's refusal, misuse or unexpected status.
    ///
    /// # Panics
    /// Panics when the Plugin inserted no Pack named `pack`.
    pub fn new_pack_with(
        self: &Rc<Self>,
        pack: &str,
        resources: &str,
    ) -> Result<PackRun<'a>, Failure> {
        assert!(
            self.loaded()
                .packs
                .iter()
                .any(|inserted| inserted.name == pack),
            "the Plugin inserted no Pack named {pack}"
        );
        let mut call = RvCall {
            resources: rv_str(resources),
            ..self.new_call(RV_PACK_NEW)
        };
        let waker = Arc::new(WakerCell::default());
        let mut session = loop {
            waker.clear();
            let (status, mut session) = session::open(Verb::PackNew, |ctx| {
                let args = RvPackNewArgs {
                    size: size_field::<RvPackNewArgs>(),
                    reserved: 0,
                    ctx,
                    pack: rv_str(if call.verb == RV_PACK_NEW { pack } else { "" }),
                    refuse: pack::refuse,
                    add_tool: pack::add_tool,
                    preparation: rv_str(if call.verb == RV_PACK_NEW {
                        "\"required\""
                    } else {
                        ""
                    }),
                    waker: WakerCell::waker(&waker),
                    set_metadata: pack::metadata,
                };
                call.args = (&raw const args).cast();
                // SAFETY: `load_entry`'s caller guaranteed `entry` follows the
                // contract, and `call` and `args` are live structs that
                // nothing else uses.
                unsafe { (self.loaded().entry)(&raw mut call) }
            });
            let pending = status == RV_PENDING;
            let preparing = call.verb == runvil_plugin_sys::RV_PACK_PREPARE;
            let result = session
                .rejection(if pending { RV_OK } else { status })
                .and_then(|()| {
                    if pending && call.pack_run.is_null() {
                        Err(Failure::Misused("pending Pack requires an instance"))
                    } else if pending && (!session.tools.is_empty() || session.metadata.is_some()) {
                        Err(Failure::Misused("pending Pack published catalog data"))
                    } else if !preparing && session.metadata.is_some() {
                        Err(Failure::Misused("metadata requires RV_PACK_PREPARE"))
                    } else {
                        Ok(())
                    }
                });
            if let Err(error) = result {
                if preparing || (pending && !call.pack_run.is_null()) {
                    call.verb = RV_PACK_DELETE;
                    call.args = ptr::null();
                    call.resources = rv_str("{}");
                    // SAFETY: creation transferred this Pack to the test driver.
                    unsafe { (self.loaded().entry)(&raw mut call) };
                }
                return Err(error);
            }
            if pending {
                if preparing {
                    assert!(waker.wait(WAIT_LIMIT), "pending Pack did not wake");
                } else {
                    self.loaded().wakers.borrow_mut().push(Arc::clone(&waker));
                }
                call.verb = runvil_plugin_sys::RV_PACK_PREPARE;
                continue;
            }
            break session;
        };
        Ok(PackRun {
            run: Rc::clone(self),
            pack_id: pack.split_once('/').map_or(pack, |(_, id)| id).to_owned(),
            instance: call.pack_run,
            metadata: session.metadata.take().unwrap_or_default(),
            tools: mem::take(&mut session.tools),
            rendered: RefCell::new(Vec::new()),
            files: Files::new(),
            resources: Resources::new("{}"),
        })
    }
}

impl Loaded {
    /// Sends `RV_PACK_HELP` for the Pack named `pack` (with an empty tool
    /// name) and returns its help Markdown, or an empty string when
    /// none is set or the Plugin answers `RV_ERR_UNSUPPORTED`.
    ///
    /// # Errors
    /// Returns the [`Failure`] the Harness would report for a refusal,
    /// misuse, or unexpected status.
    ///
    /// # Panics
    /// Panics when the Plugin inserted no Pack named `pack`, which the
    /// Harness never asks for.
    pub fn pack_help(&self, pack: &str) -> Result<String, Failure> {
        self.query_help(pack, "").map(|(text, _)| text)
    }

    /// Returns the Pack's generic schemas from `RV_PACK_HELP`, in order.
    ///
    /// # Errors
    /// Returns the Plugin's refusal, misuse or unexpected status.
    ///
    /// # Panics
    /// Panics when the Plugin inserted no Pack named `pack`.
    pub fn pack_tools(&self, pack: &str) -> Result<Vec<ToolInfo>, Failure> {
        self.query_help(pack, "").map(|(_, tools)| tools)
    }

    /// Sends `RV_PACK_HELP` for the tool named `tool` inside the Pack named
    /// `pack` and returns its authoring notes Markdown, or an empty string
    /// when none is set or the Plugin answers `RV_ERR_UNSUPPORTED`.
    ///
    /// # Errors
    /// Returns the [`Failure`] the Harness would report for a refusal,
    /// misuse, or unexpected status.
    ///
    /// # Panics
    /// Panics when the Plugin inserted no Pack named `pack`, which the
    /// Harness never asks for.
    pub fn tool_help(&self, pack: &str, tool: &str) -> Result<String, Failure> {
        self.query_help(pack, tool).map(|(text, _)| text)
    }

    /// Sends `RV_PACK_HELP` for `(pack, tool)` on the loaded Plugin instance.
    fn query_help(&self, pack: &str, tool: &str) -> Result<(String, Vec<ToolInfo>), Failure> {
        assert!(
            self.packs.iter().any(|inserted| inserted.name == pack),
            "the Plugin inserted no Pack named {pack}"
        );
        let mut call = new_call(RV_PACK_HELP, self.plugin);
        let (status, mut session) = session::open(Verb::PackHelp, |ctx| {
            let args = RvPackHelpArgs {
                size: size_field::<RvPackHelpArgs>(),
                reserved: 0,
                ctx,
                pack: rv_str(pack),
                tool: rv_str(tool),
                refuse: pack::help_refuse,
                set_help: pack::set_help,
                add_tool: if tool.is_empty() {
                    pack::help_add_tool
                } else {
                    pack::reject_tool
                },
            };
            call.args = (&raw const args).cast();
            // SAFETY: `load_entry`'s caller guaranteed `entry` follows the
            // contract, and `call` and `args` are live structs that nothing
            // else uses.
            unsafe { (self.entry)(&raw mut call) }
        });
        if status == RV_ERR_UNSUPPORTED && session.refusal.is_none() && session.misuse.is_none() {
            return Ok((String::new(), Vec::new()));
        }
        session.rejection(status)?;
        Ok((
            session.help.take().unwrap_or_default(),
            mem::take(&mut session.tools),
        ))
    }

    /// What the waker of one more tool call points at. This value keeps
    /// it until the Plugin is unloaded, however soon the call ends.
    fn new_waker(&self) -> Arc<WakerCell> {
        let cell = Arc::new(WakerCell::default());
        self.wakers.borrow_mut().push(Arc::clone(&cell));
        cell
    }

    /// Sends `RV_PLUGIN_UNLOAD` and returns the Plugin's status, which the
    /// Harness ignores.
    #[must_use]
    pub fn unload(mut self) -> RvStatus {
        self.send_unload()
    }

    /// Sends `RV_PLUGIN_UNLOAD` the first time it is called, with no call
    /// open on this thread, so a function the Plugin calls answers
    /// `RV_ERR_MISUSE`.
    fn send_unload(&mut self) -> RvStatus {
        if self.unloaded {
            return RV_OK;
        }
        self.unloaded = true;
        let mut call = new_call(RV_PLUGIN_UNLOAD, self.plugin);
        // SAFETY: `load_entry`'s caller guaranteed `entry` follows the
        // contract, and `plugin` is the instance its load set, sent once.
        session::closed(|| unsafe { (self.entry)(&raw mut call) })
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        let _status = self.send_unload();
    }
}

/// A Pack the Plugin inserted as it loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct InsertedPack {
    /// The Pack's name, such as `acme/url`.
    pub name: String,
    /// The line saying what the Pack offers.
    pub description: String,
    /// The optional Lua source run after `RV_PACK_OPEN`, empty when unset.
    pub lua_prelude: String,
}

/// One run's instance of a Pack. Dropping it sends `RV_PACK_DELETE`. It
/// keeps the [`Run`] and its [`Attachment`] alive and borrows the
/// [`Loaded`] Plugin.
#[derive(Debug)]
pub struct PackRun<'a> {
    run: Rc<Run<'a>>,
    /// The Pack's id, the second segment of its name, which the tool ids
    /// and the default wire names of its tools start with.
    pack_id: String,
    /// What `RV_PACK_NEW` left in `call->pack_run`.
    instance: *mut c_void,
    metadata: serde_json::Value,
    tools: Vec<ToolInfo>,
    /// The names of the model-facing tools a render of this instance has
    /// listed, which a test may call as the model does.
    rendered: RefCell<Vec<String>>,
    /// The run's files, which the file requests of each call are
    /// performed on.
    files: Files,
    /// The Host's resources, which every step of each call is lent.
    resources: Resources,
}

impl PackRun<'_> {
    /// The public catalog metadata, or JSON null for a static Pack.
    #[must_use]
    pub fn catalog_metadata(&self) -> &serde_json::Value {
        &self.metadata
    }

    /// The tools the instance added as it was made, in order.
    #[must_use]
    pub fn tools(&self) -> &[ToolInfo] {
        &self.tools
    }

    /// The instance with `files` as the files of its run, in place of a
    /// tree with nothing but its root. Every call made from here on reads
    /// and changes them.
    #[must_use]
    pub fn with_files(mut self, files: Files) -> Self {
        self.files = files;
        self
    }

    /// The files of the run as they are, with every change its calls
    /// have made. A test reads them after a call, and may change them
    /// between two calls or two steps, as another task of a run does.
    #[must_use]
    pub fn files(&self) -> &Files {
        &self.files
    }

    /// The instance with `json` as the Host's resources for every call
    /// made from here on, in place of `{}`. A Host sends the JSON text of
    /// an object keyed by resource name, and each step of a call is lent
    /// the text as it is here.
    #[must_use]
    pub fn with_resources(mut self, json: impl Into<String>) -> Self {
        self.resources = Resources::new(json);
        self
    }

    /// Runs one call of `tool` with `arguments`, the JSON text of its
    /// arguments, to its end, as the Harness does: sends a step with
    /// [`Call::step`], and after each one that returns `RV_PENDING`
    /// waits with [`Call::wait`] until the call is due its next step.
    /// Returns the tool's own result.
    ///
    /// # Errors
    /// Returns the [`Failure`] the Harness would report for a call that
    /// breaks the contract; see [`Call::step`].
    ///
    /// # Panics
    /// Panics when the instance added no tool named `tool` and no render
    /// of it has listed one, which the Harness never calls, and when a
    /// step parks the call and the Plugin does not wake it within 60
    /// seconds; see [`Call::wait`].
    pub fn call(&self, tool: &str, arguments: &str) -> Result<ToolResult, Failure> {
        self.start(tool, arguments).run()
    }

    /// Starts one call of `tool` with `arguments`, the JSON text of its
    /// arguments, for a test that configures who asked for the call or
    /// sends each step itself. Nothing is sent until [`Call::run`] or the
    /// first [`Call::step`].
    ///
    /// # Panics
    /// Panics when the instance added no tool named `tool` and no render
    /// of it has listed one, which the Harness never calls. A model-facing
    /// tool that [`PackRun::render`] listed is called by the name it was
    /// listed under, as a model calls it.
    #[must_use]
    pub fn start(&self, tool: &str, arguments: &str) -> Call<'_> {
        assert!(
            self.tools.iter().any(|added| added.name == tool)
                || self.rendered.borrow().iter().any(|listed| listed == tool),
            "the Pack instance has no tool named {tool}"
        );
        Call {
            pack: self,
            caller: Caller::Model,
            tool: tool.to_owned(),
            arguments: arguments.to_owned(),
            section: "Test".to_owned(),
            entry: "0.0".to_owned(),
            model: String::new(),
            state: ptr::null_mut(),
            pending: false,
            ended: false,
            answer: None,
            callbacks: Callbacks::default(),
            decision: None,
            waker: self.run.loaded().new_waker(),
        }
    }

    /// An `RvCall` for `verb` on this instance.
    fn new_call(&self, verb: u32) -> RvCall {
        RvCall {
            pack_run: self.instance,
            ..self.run.new_call(verb)
        }
    }
}

impl Drop for PackRun<'_> {
    fn drop(&mut self) {
        let mut call = self.new_call(RV_PACK_DELETE);
        // SAFETY: `load_entry`'s caller guaranteed `entry` follows the
        // contract, and `instance` is what its `RV_PACK_NEW` set, deleted
        // once, after each of its calls, which borrow it.
        let _status = session::closed(|| unsafe { (self.run.loaded().entry)(&raw mut call) });
    }
}

/// One tool call, step by step. Dropping it while its last step returned
/// `RV_PENDING` sends `RV_TOOL_CANCEL`, as the Harness does when it
/// abandons a call. It borrows the [`PackRun`], so the instance is deleted
/// only after each of its calls has ended.
#[derive(Debug)]
pub struct Call<'a> {
    pack: &'a PackRun<'a>,
    caller: Caller,
    tool: String,
    arguments: String,
    section: String,
    entry: String,
    model: String,
    /// What the last step left in `call->tool_call`.
    state: *mut c_void,
    /// Whether the last step returned `RV_PENDING`.
    pending: bool,
    ended: bool,
    /// The answer to the file request the last step made, which the next
    /// step is lent.
    answer: Option<file::Answer>,
    callbacks: Callbacks,
    decision: Option<Decision>,
    /// What the call's waker points at: whether the Plugin has woken the
    /// call since its last step began. The [`Loaded`] Plugin keeps it
    /// too, until the Plugin is unloaded.
    waker: Arc<WakerCell>,
}

impl Call<'_> {
    /// Review each question after the step returns. The next step gets
    /// the decision. By default the Plugin skips review.
    ///
    /// # Panics
    /// Panics if the call has already started.
    #[must_use]
    pub fn with_approval(
        mut self,
        review: impl Fn(&PermissionRequest) -> Decision + Send + Sync + 'static,
    ) -> Self {
        self.assert_unstarted();
        self.callbacks.approval = Some(Box::new(review));
        self
    }

    /// Receive each step's combined preview, including the last step.
    ///
    /// # Panics
    /// Panics if the call has already started.
    #[must_use]
    pub fn with_output(mut self, output: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.assert_unstarted();
        self.callbacks.output = Some(Box::new(output));
        self
    }

    /// Sets who asked for the call, in place of [`Caller::Model`].
    ///
    /// # Panics
    /// Panics when a step of the call has been sent already.
    #[must_use]
    pub fn with_caller(mut self, caller: Caller) -> Self {
        self.assert_unstarted();
        self.caller = caller;
        self
    }

    /// Sets the name of the section that made the call, in place of
    /// `"Test"`.
    ///
    /// # Panics
    /// Panics when a step of the call has been sent already.
    #[must_use]
    pub fn with_section(mut self, section: impl Into<String>) -> Self {
        self.assert_unstarted();
        self.section = section.into();
        self
    }

    /// Sets the section entry (`sys.id`) that made the call, in place of
    /// `"0.0"`. An empty string lends an empty `entry`, which
    /// [`ToolCall::entry`](crate::ToolCall::entry) reads as `None`.
    ///
    /// # Panics
    /// Panics when a step of the call has been sent already.
    #[must_use]
    pub fn with_entry(mut self, entry: impl Into<String>) -> Self {
        self.assert_unstarted();
        self.entry = entry.into();
        self
    }

    /// Sets the JSON text describing the model of the round that asked
    /// for the call, in place of an empty string. An empty string lends
    /// an empty `model`, which [`ToolCall::model`](crate::ToolCall::model)
    /// reads as `None`.
    ///
    /// # Panics
    /// Panics when a step of the call has been sent already, or when
    /// `model` is neither empty nor the JSON text of an object, which the
    /// Harness never sends.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.assert_unstarted();
        let model = model.into();
        assert!(
            model.is_empty() || json::is_object(&model),
            "the model must be a JSON object or empty: {model}"
        );
        self.model = model;
        self
    }

    /// Runs the call to its end, as [`PackRun::call`] does: waits with
    /// [`Call::wait`] until the call is due its next step, and then sends
    /// a step with [`Call::step`], until a step ends the call.
    ///
    /// # Errors
    /// Returns the [`Failure`] the Harness would report for a call that
    /// breaks the contract; see [`Call::step`].
    ///
    /// # Panics
    /// Panics when the call has ended, when `caller` is
    /// [`Caller::Script`] and `model` is not empty, or when a step parks
    /// the call and the Plugin does not wake it within 60 seconds; see
    /// [`Call::step`] and [`Call::wait`].
    pub fn run(mut self) -> Result<ToolResult, Failure> {
        loop {
            self.wait();
            if let Some(result) = self.step()? {
                return Ok(result);
            }
        }
    }

    /// Checks that no step of the call has been sent yet.
    fn assert_unstarted(&self) {
        assert!(
            self.state.is_null() && !self.pending && !self.ended,
            "the call's origin and model are fixed before its first step"
        );
    }

    /// Sends one `RV_TOOL_CALL`. Returns `None` when the step returned
    /// `RV_PENDING`, which parks the call, and the tool's own result once
    /// the call ended. [`Call::wait`] blocks until a parked call is due
    /// its next step. This sends a step whether or not one is due,
    /// because the contract lets a Host send a step that no wake asked
    /// for.
    ///
    /// A file request the step made is performed on the run's [`Files`]
    /// before this returns, and the call's next step is lent the answer.
    /// A call that is dropped before that step leaves the operation done.
    ///
    /// The step is lent the run's resources and the call's waker, the
    /// same one at every step. A wake that came before the step is
    /// answered by it, and a wake from its beginning on asks for the step
    /// after it.
    ///
    /// # Errors
    /// Returns the [`Failure`] the Harness would report, checked in the
    /// Harness's order: a misuse, then a step that finished and still
    /// returned `RV_PENDING`, then a status other than `RV_OK`, then a
    /// step that returned `RV_OK` without finishing. A failure ends the
    /// call, and the file request of a step that failed is not performed.
    ///
    /// # Panics
    /// Panics when the call has ended, or when `caller` is
    /// [`Caller::Script`] and `model` is not empty, which the Harness
    /// never sends.
    pub fn step(&mut self) -> Result<Option<ToolResult>, Failure> {
        assert!(!self.ended, "the call has ended and takes no more steps");
        assert!(
            self.caller != Caller::Script || self.model.is_empty(),
            "a script call has no model: {}",
            self.model
        );
        let mut call = RvCall {
            tool_call: self.state,
            resources: rv_str(self.pack.resources.text()),
            ..self.pack.new_call(RV_TOOL_CALL)
        };
        // The answer and what it points to stay valid until this
        // function returns, which is after the step has.
        let answer = self.answer.take();
        let lent = answer.as_ref().map(file::Answer::raw);
        // This step answers every wake so far. The cell's lock is let go
        // before the Plugin runs, because a Plugin may wake the call on
        // this thread during the step.
        self.waker.clear();
        let (status, mut session) = session::open(Verb::ToolCall, |ctx| {
            let args = RvToolCallArgs {
                size: size_field::<RvToolCallArgs>(),
                caller: match self.caller {
                    Caller::Model => RV_CALLER_MODEL,
                    Caller::Script => RV_CALLER_SCRIPT,
                },
                ctx,
                tool: rv_str(&self.tool),
                arguments: rv_str(&self.arguments),
                finish: call::finish,
                file_stat: file::file_stat,
                file_list: file::file_list,
                file_read: file::file_read,
                answer: lent.as_ref().map_or(ptr::null(), ptr::from_ref),
                file_write: file::file_write,
                file_append: file::file_append,
                file_mkdir: file::file_mkdir,
                file_remove: file::file_remove,
                file_rename: file::file_rename,
                file_copy: file::file_copy,
                reserved_resources: runvil_plugin_sys::RvStr {
                    ptr: ptr::null(),
                    len: 0,
                },
                waker: WakerCell::waker(&self.waker),
                section: rv_str(&self.section),
                entry: rv_str(&self.entry),
                model: rv_str(&self.model),
                emit: self.callbacks.output.as_ref().map(|_| call::emit as _),
                request_permission: self
                    .callbacks
                    .approval
                    .as_ref()
                    .map(|_| call::request_permission as _),
                permission_answer: match self.decision.take() {
                    None => RV_PERMISSION_NONE,
                    Some(Decision::AllowOnce) => RV_PERMISSION_ALLOW_ONCE,
                    Some(Decision::Deny) => RV_PERMISSION_DENY,
                },
            };
            call.args = (&raw const args).cast();
            // SAFETY: `load_entry`'s caller guaranteed `entry` follows the
            // contract, and `call`, `args`, and the answer `args` names
            // are live structs that nothing else uses.
            unsafe { (self.pack.run.loaded().entry)(&raw mut call) }
        });
        self.state = call.tool_call;
        self.pending = status == RV_PENDING;
        let outcome = call::judge(status, &mut session);
        if !matches!(outcome, Ok(None)) {
            self.end();
        }
        // Invoke test code only after leaving the C boundary.
        if let Some(output) = self
            .callbacks
            .output
            .as_ref()
            .filter(|_| !session.output.is_empty())
        {
            output(&session.output);
        }
        if matches!(outcome, Ok(None)) {
            self.answer = session
                .request
                .as_ref()
                .map(|request| file::Answer::to(request, &self.pack.files));
            if let Some(request) = session.permission {
                self.decision = Some(
                    self.callbacks
                        .approval
                        .as_ref()
                        .map_or(Decision::Deny, |review| review(&request)),
                );
            }
        }
        outcome
    }

    /// Blocks until the call is due its next step, as the Harness waits
    /// before it sends one. It returns at once in three cases:
    ///
    /// - No step was sent yet. A call's first step is due as soon as the
    ///   call starts, as [`Call::step`] sends it without a wake.
    /// - The last step made a file or permission request. Its answer is ready.
    /// - The Plugin has woken the call since its last step began.
    ///
    /// Otherwise the call is parked, and this blocks until the Plugin
    /// wakes it, from any thread.
    ///
    /// # Panics
    /// Panics when the call has ended, which is due no step, as
    /// [`Call::step`] panics for such a call. Panics when the call is
    /// parked and no wake comes within 60 seconds, with a sentence that
    /// says so, so a call that is never woken fails its test and does not
    /// hang it.
    pub fn wait(&self) {
        self.wait_for(WAIT_LIMIT);
    }

    /// [`Call::wait`], with `limit` as the time a wake may take.
    fn wait_for(&self, limit: Duration) {
        assert!(!self.ended, "the call has ended and waits for no step");
        // A call that has not ended and is not pending was sent no step
        // yet, and an answer is here only after a step made a request.
        if !self.pending || self.answer.is_some() || self.decision.is_some() {
            return;
        }
        assert!(
            self.waker.wait(limit),
            "the call of the tool {} was not woken within {limit:?}: its last step returned \
             RV_PENDING with no file request, so its next step is due only after the Plugin \
             wakes the call",
            self.tool
        );
    }

    /// Whether the Plugin has woken the call since its last step began,
    /// for this crate's own tests, which check a wake without waiting
    /// for one.
    #[cfg(test)]
    pub(crate) fn is_woken(&self) -> bool {
        self.waker.wait(Duration::ZERO)
    }

    /// Ends the call: sends `RV_TOOL_CANCEL` when its last step returned
    /// `RV_PENDING`, so the Plugin frees the call's state. No lock is held
    /// meanwhile, because a Plugin may wake the call as it frees that
    /// state.
    fn end(&mut self) {
        self.ended = true;
        if !mem::take(&mut self.pending) {
            return;
        }
        let mut call = RvCall {
            tool_call: self.state,
            ..self.pack.new_call(RV_TOOL_CANCEL)
        };
        // SAFETY: `load_entry`'s caller guaranteed `entry` follows the
        // contract, and the call's last step returned `RV_PENDING`, so its
        // state is canceled here once.
        let _status = session::closed(|| unsafe { (self.pack.run.loaded().entry)(&raw mut call) });
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

/// Why the Harness would reject a call into the Plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The Plugin declined, with this reason.
    Refused(String),
    /// The Plugin broke the contract in the way named.
    Misused(&'static str),
    /// The call returned this status without a refusal or a misuse.
    Status(RvStatus),
    /// `RV_PLUGIN_LOAD` returned `RV_OK` without describing the Plugin.
    Undescribed,
    /// `RV_TOOL_CALL` returned `RV_OK` without finishing the call.
    Unfinished,
    /// The Host rejected a rendered tool or a replay record.
    Rejected(String),
}

/// The `RvHost` every call hands the Plugin.
pub(crate) static HOST: RvHost = RvHost {
    size: size_field::<RvHost>(),
    api_major: RV_API_MAJOR,
    api_minor: RV_API_MINOR,
    reserved: 0,
};

/// An `RvCall` for `verb` with this fake Host's `RvHost`, the Plugin
/// instance `plugin`, and nothing else set.
fn new_call(verb: u32, plugin: *mut c_void) -> RvCall {
    RvCall {
        size: size_field::<RvCall>(),
        verb,
        host: &raw const HOST,
        plugin,
        pack_run: ptr::null_mut(),
        args: ptr::null(),
        tool_call: ptr::null_mut(),
        plugin_host: ptr::null_mut(),
        plugin_run: ptr::null_mut(),
        resources: rv_str("{}"),
    }
}
