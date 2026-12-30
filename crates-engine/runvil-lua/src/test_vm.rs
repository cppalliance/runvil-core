#![cfg(test)]
//! The lua test hub: the test VM builder, a section VM set up the way
//! section setup builds one, through construction, the run's limits,
//! Engine injection, and the persistent Engine globals, with the control
//! globals and coroutine shims on request, handed back with named handles
//! to what the VM shares; the access fixture; the block driver, which
//! runs a block as a coroutine and answers its store requests; the
//! one-shot [`run_chunk`] over it; the tool fixtures as data; and the
//! scope a VM's offers resolve to.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use mlua::FromLuaMulti;
use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::seed::RunSeed;
use runvil_engine_types::tools::ToolCatalog;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_types::{
    ErrorCode, ModelBinding, ModelBindings, ModelCatalog, ToolDescriptor, ToolId, place,
};
use runvil_vfs::{Access, Origin, Store, VfsRef};
use serde_json::{Value as Json, json};

use crate::error::{Result, UNNAMED_FILE, make_lua_runtime_error};
use crate::tests::recording::null_emitter;
use crate::{
    Answer, CoroStep, LuaBlockResult, LuaProgram, ModelSelectTarget, OfferedTool, Request,
    RosterEntry, SectionRead, SectionVm, ToolSet, YieldParse, make_store_failure_error,
    store_error_message,
};

/// The one guard-nonce seed of every test VM.
pub(crate) const TEST_SEED: RunSeed = RunSeed::from_bytes([0x73; 32]);

/// The section a test VM reports under unless `section` names another.
pub(crate) const TEST_SECTION: &str = "Test";

/// The guard nonce [`TEST_SEED`] mints, for a test that drives a section
/// VM's construction itself.
#[track_caller]
pub(crate) fn test_nonce() -> GuardNonce {
    GuardNonce::from_seed(&TEST_SEED)
}

/// What the block driver answers a test VM's store requests with: a
/// store, and the access capability whose identity views it.
#[derive(Clone)]
pub(crate) struct ScopedAccess {
    /// The capability under whose identity the driver views the store.
    pub(crate) access: Arc<Access>,
    /// The store the driver's views operate on.
    pub(crate) store: Store,
}

impl ScopedAccess {
    /// A new, empty store, beside the root capability a fresh default
    /// handle acquires under `origin`.
    #[track_caller]
    pub(crate) fn acquire(origin: Origin) -> ScopedAccess {
        let access = VfsRef::default()
            .acquire(origin)
            .expect("the test handle acquires");
        ScopedAccess {
            access: Arc::new(access),
            store: Store::new(),
        }
    }

    /// A view of the store under this access: the view the block driver
    /// performs each store request through, and the one a test seeds and
    /// reads through under the same identity.
    #[track_caller]
    pub(crate) fn store_view(&self) -> Access {
        self.store
            .view(&self.access)
            .expect("a live access views the store")
    }
}

/// A fresh store beside a fresh access capability: the vended identity is
/// the test's own, so seeding through the store view and the driver's
/// store ops never meet a second live identity.
#[track_caller]
pub(crate) fn fresh_access() -> ScopedAccess {
    ScopedAccess::acquire(Origin::new("lua test fixture"))
}

/// Runs `program` as a block on `vm` to its end, answering each store
/// request the block yields through `access`'s store view, the way the
/// executor answers one: the operation's outcome, or its failure under the
/// model-facing message, placed on the calling line.
///
/// # Errors
/// Returns the block's own failure, a store failure it did not catch
/// included.
///
/// # Panics
/// Panics when the block yields any request but a store one: the driver
/// answers no other.
#[track_caller]
pub(crate) fn drive_block(
    vm: &SectionVm,
    program: &LuaProgram,
    access: &ScopedAccess,
) -> Result<LuaBlockResult> {
    drive_block_with_catalog(vm, program, access, &ModelCatalog::empty())
}

#[track_caller]
pub(crate) fn drive_block_with_catalog(
    vm: &SectionVm,
    program: &LuaProgram,
    access: &ScopedAccess,
    catalog: &ModelCatalog,
) -> Result<LuaBlockResult> {
    let view = access.store_view();
    let mut step = vm.start_block_coro(program)?;
    loop {
        let (thread, values) = match step {
            CoroStep::Done(result) => return Ok(result),
            CoroStep::Yielded(thread, values) => (thread, values),
        };
        let answer = match vm.request_from_yield(&values) {
            YieldParse::Request(Request::Store { op }) => {
                view.perform(&op).map(Answer::Store).map_err(|cause| {
                    let failure =
                        make_store_failure_error(&cause, store_error_message(&op, &cause));
                    place(failure, UNNAMED_FILE, vm.call_line())
                })
            }
            YieldParse::Request(Request::ModelAvailable { kind }) => {
                let entries = catalog
                    .models()
                    .iter()
                    .filter(|info| kind.is_none_or(|expected| info.kind == Some(expected)))
                    .cloned()
                    .collect();
                Ok(Answer::ModelList(entries))
            }
            YieldParse::Request(Request::ModelSelect {
                target,
                changes,
                reset_thinking,
                set_current,
            }) => (|| -> Result<Answer> {
                let base = match target {
                    ModelSelectTarget::Role(role) => vm
                        .bound_models
                        .binding(role.as_str())
                        .cloned()
                        .ok_or_else(|| {
                            make_lua_runtime_error(format!(
                                "the caller supplied no model for the {} role",
                                role.as_str()
                            ))
                        })?,
                    ModelSelectTarget::Handle(binding) => *binding,
                };
                let selected = base.configure(changes, reset_thinking)?;
                if set_current {
                    vm.set_current_model(selected.clone())?;
                }
                Ok(Answer::ModelHandle(Box::new(selected)))
            })(),
            YieldParse::Request(Request::ModelCurrent) => match vm.current_model() {
                Ok(Some(binding)) => Ok(Answer::ModelHandle(Box::new(binding))),
                Ok(None) => Err(make_lua_runtime_error("the caller supplied no model")),
                Err(error) => Err(error),
            },
            YieldParse::Request(other) => {
                panic!("the block driver answers store/model requests alone, got {other:?}")
            }
            YieldParse::Refused(refusal) => Err(refusal),
            YieldParse::Malformed(failure) => return Err(failure),
        };
        step = vm.resume_block_coro_answer(program, &thread, answer)?;
    }
}

/// Compiles `source` as the one block of a test prompt.
#[track_caller]
pub(crate) fn block(source: &str) -> LuaProgram {
    LuaProgram::compile(source, UNNAMED_FILE, "test program", NonZeroU32::MIN)
        .expect("the test block compiles")
}

/// The text a block ended with: `None` for a block that ran off its end
/// or returned no text.
///
/// # Errors
/// Returns a `LuaRuntime` failure for a block that ended in a `jump`.
pub(crate) fn returned_text(result: LuaBlockResult) -> Result<Option<String>> {
    match result {
        LuaBlockResult::RanOff => Ok(None),
        LuaBlockResult::Returned(value) => Ok(value),
        LuaBlockResult::Jump(path, _) => {
            Err(make_lua_runtime_error(format!("unexpected jump to {path}")))
        }
    }
}

/// The result of running a section's Lua block with [`run_chunk`].
#[derive(Debug, Clone)]
pub(crate) struct LuaOutcome {
    /// The chunk's top-level return value, if it returned one (the finish case).
    pub(crate) returned: Option<String>,
    /// The `var` table after the block ran, as JSON, for prose substitution.
    pub(crate) var: Json,
}

/// Runs a section's Lua chunk as a block with `args` (a JSON object) and
/// `sys` exposed, a writable `var` table available, and every yield shim
/// installed, returning the block's return value and the final `var`. The
/// block driver answers its `store` calls through `access`. `log` reports
/// through `emitter` under `section`; direct `print` is unavailable.
///
/// The `tools` table is the same validating one every section VM installs,
/// over an empty shared set: a chunk that calls `tools.offer(...)` fails
/// loudly because the run offers no tool.
///
/// # Errors
/// Returns the failure if the sandbox cannot be built, `args`, `sys`, or
/// `var` cannot be bridged, `source` does not compile, the block fails (a `store` failure it did not
/// catch is that store failure), or it returns a value that cannot be
/// rendered as a result string.
pub(crate) fn run_chunk(
    source: &str,
    args: &Json,
    sys: &Json,
    access: &ScopedAccess,
    emitter: &Emitter,
    section: &str,
) -> Result<LuaOutcome> {
    let mut vm = SectionVm::new(
        &GuardNonce::from_seed(&RunSeed::from_bytes([0; 32])),
        emitter,
        section,
    )?
    .inject_test_values(args, sys)
    .map_err(|failure| failure.teardown(emitter, section))?;
    vm.install_engine_globals(emitter, section)?;
    vm.install_control_globals(|path: String, _| {
        Ok::<SectionRead, std::convert::Infallible>(SectionRead::Missing(make_lua_runtime_error(
            format!("section `{path}` not found"),
        )))
    })?;
    vm.install_coro_shims(1)?;
    let program = LuaProgram::compile(source, UNNAMED_FILE, "test program", NonZeroU32::MIN)?;
    let returned = returned_text(drive_block(&vm, &program, access)?)?;
    let var = vm.var()?;
    Ok(LuaOutcome { returned, var })
}

/// A tool as data under `id`, described as `<id> tool`.
#[track_caller]
pub(crate) fn tool_at(id: &str) -> ToolDescriptor {
    ToolId::parse(id)
        .expect("a fixture tool id is a valid tool id")
        .into_tool_info(format!("{id} tool"), json!({ "type": "object" }))
}

/// The `tools/echo` fixture tool as data. No implementation is ever
/// called: the VM binds `ToolDescriptor` values and dispatch sees canned outputs.
#[track_caller]
pub(crate) fn echo_tool() -> ToolDescriptor {
    tool_at("tools/echo")
}

/// The tool set whose run catalog is `tools`, with nothing declared and no
/// roster.
#[track_caller]
pub(crate) fn catalog_set(tools: impl IntoIterator<Item = ToolDescriptor>) -> ToolSet {
    ToolSet::new(
        Vec::new(),
        BTreeMap::new(),
        ToolCatalog::new(tools).expect("a fixture catalog's ids differ"),
    )
}

/// The run the offer tests share: `web` (`web/fetch`, `web/search`) and
/// `user-input` (`user-input/ask`) declared; `gh` (`gh/issues.list`,
/// `gh/search`) in the catalog but undeclared; `subagents`, with no tool,
/// able to serve; and `mcp` unable to, because "the mcp server is down".
/// Every tool takes its default wire name.
#[track_caller]
pub(crate) fn offer_set() -> ToolSet {
    let pack = |name: &str| {
        runvil_types::PackId::parse(name).expect("a fixture Pack id is a valid Pack id")
    };
    let usable = |name: &str| {
        (
            pack(name),
            RosterEntry::Usable {
                vendor: "acme".to_owned(),
            },
        )
    };
    ToolSet::new(
        vec![pack("web"), pack("user-input")],
        [
            usable("gh"),
            (
                pack("mcp"),
                RosterEntry::Unavailable {
                    reason: "the mcp server is down".to_owned(),
                },
            ),
            usable("subagents"),
            usable("user-input"),
            usable("web"),
        ]
        .into_iter()
        .collect(),
        ToolCatalog::new(
            [
                "gh/issues.list",
                "gh/search",
                "user-input/ask",
                "web/fetch",
                "web/search",
            ]
            .map(tool_at),
        )
        .expect("the fixture ids differ"),
    )
}

/// The offers `vm` recorded, each as `<mode>:<tool or Pack id>`, the mode
/// `static` or `dynamic`, in call order.
#[track_caller]
pub(crate) fn offers(vm: &SectionVm) -> Vec<String> {
    vm.offers()
        .lock()
        .expect("the offers mutex is not poisoned")
        .iter()
        .map(|(target, mode)| {
            let mode = match mode {
                crate::OfferMode::Static => "static",
                crate::OfferMode::Dynamic => "dynamic",
            };
            match target {
                crate::bindings::OfferTarget::Tool(id) => format!("{mode}:{id}"),
                crate::bindings::OfferTarget::Pack(pack) => format!("{mode}:{pack}"),
            }
        })
        .collect()
}

/// A test VM whose `tools` table is installed over `set`.
#[track_caller]
pub(crate) fn lua_over(set: ToolSet) -> BuiltVm {
    TestVm::new().tools(set).build()
}

/// Runs `check` against `count` fresh section VMs, each with its own Lua
/// hash seed, [`offer_set`] installed, and the coroutine shims active.
#[track_caller]
pub(crate) fn for_each_vm_seed(count: usize, mut check: impl FnMut(BuiltVm)) {
    for _ in 0..count {
        check(TestVm::new().tools(offer_set()).shims().build());
    }
}

/// The wire names of the tools `vm`'s static offers name, in order: a
/// catalog tool's wire name and an adhoc tool's name.
#[track_caller]
pub(crate) fn scoped(vm: &SectionVm) -> Vec<String> {
    vm.current_static_set()
        .expect("the scope resolves")
        .iter()
        .map(|tool| match tool {
            OfferedTool::Catalog(_, info) => info.effective_wire_name().into_owned(),
            OfferedTool::Adhoc(binding) => binding.alias().to_owned(),
        })
        .collect()
}

/// The ids of the tools `vm`'s dynamic offers name, in order.
#[track_caller]
pub(crate) fn dynamic(vm: &SectionVm) -> Vec<String> {
    let bound = vm.current_static_set().expect("the scope resolves");
    vm.current_dynamic_set(&bound)
        .expect("the dynamic set resolves")
        .iter()
        .map(|tool| tool.id().to_string())
        .collect()
}

type Selection = Arc<Mutex<Option<ModelBinding>>>;

/// One `require` resolver entry: the path as written, and the library it
/// resolves to.
pub(crate) type LibraryEntry = (&'static str, crate::Library);

/// A section VM's setup as data. Unset, the VM shares an empty tool and
/// model set, reports nowhere under [`TEST_SECTION`], is driven over a
/// fresh store, and gets an empty `args`, `sys`, and `var`.
pub(crate) struct TestVm<'a> {
    tools: ToolSet,
    models: ModelBindings,
    catalog: runvil_types::ModelCatalog,
    access: Option<ScopedAccess>,
    emitter: Emitter,
    section: &'a str,
    args: Option<&'a Json>,
    item: Option<&'a Json>,
    sys: Option<&'a Json>,
    var: Option<&'a Json>,
    limits: Option<usize>,
    /// The reader behind the `prompt` reads, set when the VM takes the
    /// control globals and the coroutine shims.
    shims: Option<TestRead>,
    /// The libraries `require` resolves and loads when installed.
    libraries: Option<Vec<LibraryEntry>>,
}

/// The reader behind a test VM's `prompt` reads: the path as written, and
/// the library whose code made the read, if any.
type TestRead = Box<dyn Fn(String, Option<crate::LibraryKey>) -> SectionRead + Send + Sync>;

impl<'a> TestVm<'a> {
    #[track_caller]
    pub(crate) fn new() -> Self {
        Self {
            tools: ToolSet::default(),
            models: ModelBindings::default(),
            catalog: runvil_types::ModelCatalog::empty(),
            access: None,
            emitter: null_emitter(),
            section: TEST_SECTION,
            args: None,
            item: None,
            sys: None,
            var: None,
            limits: None,
            shims: None,
            libraries: None,
        }
    }

    /// The run's tool set, shared with the VM.
    #[track_caller]
    pub(crate) fn tools(mut self, tools: ToolSet) -> Self {
        self.tools = tools;
        self
    }

    /// The run's model set, shared with the VM.
    #[track_caller]
    pub(crate) fn models(mut self, models: ModelBindings) -> Self {
        self.models = models;
        self
    }

    /// The caller's model catalog exposed through `models.available`.
    #[track_caller]
    pub(crate) fn catalog(mut self, catalog: runvil_types::ModelCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    /// The store the block driver answers the VM's store requests in,
    /// beside the access whose identity views it.
    #[track_caller]
    pub(crate) fn access(mut self, access: ScopedAccess) -> Self {
        self.access = Some(access);
        self
    }

    /// The emitter every setup step and the teardown report through.
    #[track_caller]
    pub(crate) fn emitter(mut self, emitter: &Emitter) -> Self {
        self.emitter = emitter.clone();
        self
    }

    /// The section every report names.
    #[track_caller]
    pub(crate) fn section(mut self, section: &'a str) -> Self {
        self.section = section;
        self
    }

    /// The chain's arguments, a JSON object, which Engine injection
    /// installs as the read-only `args` table; unset, an empty object.
    #[track_caller]
    pub(crate) fn args(mut self, args: &'a Json) -> Self {
        self.args = Some(args);
        self
    }

    /// A spawned task chain's `item` seed, installed on the `_G` guard as a
    /// read-only JSON view (or scalar Lua value); unset, `item` reads nil.
    #[track_caller]
    pub(crate) fn item(mut self, item: &'a Json) -> Self {
        self.item = Some(item);
        self
    }

    /// The `sys` value Engine injection seals.
    #[track_caller]
    pub(crate) fn sys(mut self, sys: &'a Json) -> Self {
        self.sys = Some(sys);
        self
    }

    /// The value the guarded `var` starts from.
    #[track_caller]
    pub(crate) fn var(mut self, var: &'a Json) -> Self {
        self.var = Some(var);
        self
    }

    /// The run's Lua heap ceiling, applied before Engine injection.
    #[track_caller]
    pub(crate) fn limits(mut self, memory_bytes: usize) -> Self {
        self.limits = Some(memory_bytes);
        self
    }

    /// The control globals, whose prompt reads find no section, and every
    /// coroutine yield shim.
    #[track_caller]
    pub(crate) fn shims(self) -> Self {
        self.reading(|path, _| {
            SectionRead::Missing(crate::make_lua_runtime_error(format!(
                "section `{path}` not found"
            )))
        })
    }

    /// [`shims`](Self::shims), with the `prompt` reads answered by `read`.
    #[track_caller]
    pub(crate) fn reading(
        mut self,
        read: impl Fn(String, Option<crate::LibraryKey>) -> SectionRead + Send + Sync + 'static,
    ) -> Self {
        self.shims = Some(Box::new(read));
        self
    }

    /// Installs `require` over `entries`, rendering library prose verbatim.
    /// Enables [`shims`](Self::shims) when neither it nor
    /// [`reading`](Self::reading) was set.
    #[track_caller]
    pub(crate) fn with_libraries(mut self, entries: Vec<LibraryEntry>) -> Self {
        if self.shims.is_none() {
            self = self.shims();
        }
        self.libraries = Some(entries);
        self
    }

    /// [`with_libraries`](Self::with_libraries) over an empty library set,
    /// where every path is missing.
    #[track_caller]
    pub(crate) fn with_empty_require(self) -> Self {
        self.with_libraries(Vec::new())
    }

    /// Builds the VM through Engine injection and stops there, so nothing
    /// installs after it, the persistent Engine globals included, failing
    /// the test at the first setup step that fails. [`shims`](Self::shims)
    /// needs the Engine globals, so a VM stopped here does not take it.
    #[track_caller]
    pub(crate) fn inject(mut self) -> SectionVm {
        assert!(
            self.shims.is_none(),
            "shims() needs the Engine globals, which inject() stops before"
        );
        self.run_injection().0
    }

    /// Builds the VM, failing the test at the first setup step that fails.
    #[track_caller]
    pub(crate) fn build(mut self) -> BuiltVm {
        let (mut vm, selection, access, catalog) = self.run_injection();
        vm.install_engine_globals(&self.emitter, self.section)
            .expect("the Engine globals install");
        if let Some(item) = self.item {
            vm.install_item(item).expect("the item global installs");
        }
        let shims = self.shims.is_some();
        if let Some(read) = self.shims.take() {
            vm.install_control_globals(move |path, from| {
                Ok::<SectionRead, std::convert::Infallible>(read(path, from))
            })
            .expect("the control globals install");
            vm.install_coro_shims(1)
                .expect("the coroutine shims install");
        }
        if let Some(entries) = self.libraries.take() {
            let entries = Arc::new(entries);
            let resolved = Arc::clone(&entries);
            vm.install_require(
                move |path| {
                    resolved
                        .iter()
                        .find(|(written, _)| *written == path)
                        .map(|(_, library)| (library.key.clone(), library.path.clone()))
                        .ok_or_else(|| {
                            make_lua_runtime_error(format!("section `{path}` not found"))
                        })
                },
                move |key| {
                    entries
                        .iter()
                        .find(|(_, library)| &library.key == key)
                        .map(|(_, library)| library.clone())
                        .ok_or_else(|| {
                            make_lua_runtime_error(format!(
                                "library `{}` not found",
                                key.identity()
                            ))
                        })
                },
                |template, _, _| Ok(template.to_owned()),
                &self.emitter,
                self.section,
            )
            .expect("require must install");
        }
        BuiltVm {
            vm,
            selection,
            access,
            catalog,
            emitter: self.emitter,
            section: self.section.to_owned(),
            shims,
        }
    }

    /// Construction, the limits, and Engine injection, handing back the VM
    /// beside its selection (which starts on the default binding, if any)
    /// and the access it shares.
    #[track_caller]
    fn run_injection(&mut self) -> (SectionVm, Selection, ScopedAccess, Arc<ModelCatalog>) {
        let tools = Arc::new(std::mem::take(&mut self.tools));
        let set = Arc::new(std::mem::take(&mut self.models));
        let catalog = Arc::new(std::mem::take(&mut self.catalog));
        let selection = Arc::new(Mutex::new(set.binding("default").cloned()));
        let access = self.access.take().unwrap_or_else(fresh_access);
        let fresh =
            SectionVm::new_for_section(&test_nonce(), &tools, &set, &self.emitter, self.section)
                .expect("the test VM builds");
        if let Some(memory_bytes) = self.limits {
            fresh
                .apply_lua_limits(memory_bytes)
                .expect("the limits apply");
        }
        let empty = json!({});
        let vm = fresh
            .inject_values(
                self.args.unwrap_or(&empty),
                self.sys.cloned().unwrap_or_else(|| json!({})),
                self.var,
                &selection,
            )
            .expect("the Engine values inject");
        (vm, selection, access, catalog)
    }
}

/// A built test VM: the section VM, which it derefs to, beside the selection
/// and access it shares.
pub(crate) struct BuiltVm {
    vm: SectionVm,
    /// The section's current-model selection, which injection received.
    pub(crate) selection: Selection,
    /// The store the block driver answers the VM's store requests in,
    /// beside the access whose identity views it.
    pub(crate) access: ScopedAccess,
    catalog: Arc<ModelCatalog>,
    emitter: Emitter,
    section: String,
    shims: bool,
}

impl BuiltVm {
    /// Runs `program` as a block to its end, the block driver answering
    /// its store and model requests. The VM needs the coroutine shims.
    ///
    /// # Errors
    /// Returns the block's own failure.
    #[track_caller]
    pub(crate) fn drive(&self, program: &LuaProgram) -> Result<LuaBlockResult> {
        drive_block_with_catalog(&self.vm, program, &self.access, &self.catalog)
    }

    /// Runs `source` inside a block coroutine when shims are installed,
    /// returning the JSON-encoded result (or `"nil"`).
    #[track_caller]
    fn drive_json(&self, expression: &str) -> String {
        let wrapped = format!(
            "local __val = (function()\nreturn {expression}\nend)()\n\
             if __val == nil then return 'nil' end\n\
             return json.encode(__val)"
        );
        let program = LuaProgram::compile(&wrapped, UNNAMED_FILE, "probe", NonZeroU32::MIN)
            .or_else(|_| {
                let stmt = format!(
                    "local __val = (function()\n{expression}\nend)()\n\
                     if __val == nil then return 'nil' end\n\
                     return json.encode(__val)"
                );
                LuaProgram::compile(&stmt, UNNAMED_FILE, "probe", NonZeroU32::MIN)
            })
            .unwrap_or_else(|error| panic!("{expression}: {error}"));
        match self
            .drive(&program)
            .unwrap_or_else(|error| panic!("{expression}: {error}"))
        {
            LuaBlockResult::Returned(Some(text)) => text,
            other => panic!("{expression}: expected JSON string, got {other:?}"),
        }
    }

    /// Evaluates `source` on the VM's main state under the chunk name
    /// `probe`, failing the test when it raises.
    #[track_caller]
    pub(crate) fn eval<T: FromLuaMulti>(&self, source: &str) -> T {
        self.vm
            .lua()
            .load(source)
            .set_name("probe")
            .eval()
            .expect("the test chunk runs")
    }

    /// Runs `source` on the VM's main state (or as a block coroutine when shims
    /// are installed) under the chunk name `probe` for its effects, failing the
    /// test when it raises.
    #[track_caller]
    pub(crate) fn exec(&self, source: &str) {
        if self.shims {
            let program = LuaProgram::compile(source, UNNAMED_FILE, "probe", NonZeroU32::MIN)
                .expect("the test chunk compiles");
            self.drive(&program).expect("the test chunk runs");
            return;
        }
        self.vm
            .lua()
            .load(source)
            .set_name("probe")
            .exec()
            .expect("the test chunk runs");
    }

    /// Runs `source` on the VM's main state under the chunk name `probe`
    /// and returns what it raises, failing the test when it runs clean.
    #[track_caller]
    pub(crate) fn eval_err(&self, source: &str) -> mlua::Error {
        self.vm
            .lua()
            .load(source)
            .set_name("probe")
            .exec()
            .expect_err("the test chunk must raise")
    }

    /// Runs `source` on the VM and returns the text of the `lua` failure it
    /// raises, failing the test when it returns cleanly.
    #[track_caller]
    pub(crate) fn refusal(&self, source: &str) -> String {
        if self.shims {
            let expr = format!(
                "local ok, err = pcall(function()\nreturn {source}\nend)\n\
                 if ok then return 'OK' end\n\
                 return json.encode({{ is_table = type(err) == 'table', \
                   kind = type(err) == 'table' and tostring(err.kind) or 'lua', \
                   message = tostring(err) }})"
            );
            let program = LuaProgram::compile(&expr, UNNAMED_FILE, "probe", NonZeroU32::MIN)
                .or_else(|_| {
                    let stmt = format!(
                        "local ok, err = pcall(function()\n{source}\nend)\n\
                         if ok then return 'OK' end\n\
                         return json.encode({{ is_table = type(err) == 'table', \
                           kind = type(err) == 'table' and tostring(err.kind) or 'lua', \
                           message = tostring(err) }})"
                    );
                    LuaProgram::compile(&stmt, UNNAMED_FILE, "probe", NonZeroU32::MIN)
                })
                .unwrap_or_else(|error| panic!("{source}: {error}"));
            let out = match self
                .drive(&program)
                .unwrap_or_else(|error| panic!("{source}: {error}"))
            {
                LuaBlockResult::Returned(Some(text)) => text,
                other => panic!("{source}: expected error json, got {other:?}"),
            };
            assert_ne!(out, "OK", "required {source} to raise, actual a return");
            let parsed: Json = serde_json::from_str(&out).expect("valid error json");
            let kind = parsed["kind"].as_str().unwrap_or("");
            let message = parsed["message"].as_str().unwrap_or("");
            let is_table = parsed["is_table"].as_bool().unwrap_or(false);
            assert_eq!(kind, "lua", "{source}: expected kind `lua`, got {message}");
            if is_table {
                let suffix = format!(". {}", ErrorCode::LuaRuntime.prose());
                let body = message.strip_suffix(&suffix).unwrap_or(message);
                let max_line = source.lines().count() + 1;
                let body = body
                    .strip_prefix(&format!("{UNNAMED_FILE}:"))
                    .and_then(|rest| rest.split_once(": "))
                    .filter(|(line, _)| {
                        line.parse::<usize>()
                            .is_ok_and(|n| (1..=max_line).contains(&n))
                    })
                    .map_or(body, |(_, tail)| tail);
                return body.to_owned();
            }
            return message
                .strip_prefix("probe:2: ")
                .or_else(|| message.strip_prefix("[string \"probe\"]:1: "))
                .unwrap_or(message)
                .to_owned();
        }
        let lua = self.vm.lua();
        let chunk = lua
            .load(format!("return {source}"))
            .set_name("probe")
            .into_function()
            .or_else(|_| lua.load(source).set_name("probe").into_function())
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        let error = chunk
            .call::<mlua::MultiValue>(())
            .expect_err("the test chunk must raise");
        let text = crate::error::root_text(&error);
        let head = text.split("\nstack traceback:").next().unwrap_or(&text);
        head.strip_prefix("[string \"probe\"]:1: ")
            .unwrap_or(head)
            .to_owned()
    }

    /// Asserts that each Lua expression or chunk gives the value its JSON
    /// text names, where `nil` stands for a nil result.
    #[track_caller]
    pub(crate) fn assert_values(&self, cases: &[(&str, &str)]) {
        if self.shims {
            for (expression, want) in cases {
                let got = self.drive_json(expression);
                assert_eq!(got, *want, "{expression}");
            }
            return;
        }
        let lua = self.vm.lua();
        for (expression, want) in cases {
            let chunk = lua
                .load(format!("return {expression}"))
                .set_name("probe")
                .into_function()
                .or_else(|_| lua.load(*expression).set_name("probe").into_function())
                .unwrap_or_else(|error| panic!("{expression}: {error}"));
            let got: String = lua
                .load(
                    "local chunk = ...\n\
                     local value = chunk()\n\
                     if value == nil then return 'nil' end\n\
                     return json.encode(value)",
                )
                .call(chunk)
                .unwrap_or_else(|error| panic!("{expression}: {error}"));
            assert_eq!(got, *want, "{expression}");
        }
    }

    /// Asserts that each Lua chunk raises a `lua` error whose text is the
    /// message beside it.
    #[track_caller]
    pub(crate) fn assert_raises(&self, cases: &[(&str, &str)]) {
        for (source, message) in cases {
            assert_eq!(self.refusal(source), *message, "{source}");
        }
    }

    /// Drives each source as a block coroutine and asserts that it fails
    /// with the [`ErrorCode`] and message beside it.
    #[track_caller]
    pub(crate) fn assert_block_raises(&self, cases: &[(&str, ErrorCode, &str)]) {
        for (source, code, message) in cases {
            let error = self
                .drive(&block(source))
                .expect_err("the test block must fail");
            assert_eq!(error.code, *code, "{source}: {error:?}");
            let head = error
                .message
                .split("\nstack traceback:")
                .next()
                .unwrap_or(&error.message);
            let head = head.strip_prefix("test program:1: ").unwrap_or(head);
            assert_eq!(head, *message, "{source}");
        }
    }

    /// Tears the VM down through its emitter, under its section.
    #[track_caller]
    pub(crate) fn teardown(self) {
        self.vm.teardown(&self.emitter, &self.section);
    }
}

impl Deref for BuiltVm {
    type Target = SectionVm;

    fn deref(&self) -> &SectionVm {
        &self.vm
    }
}
