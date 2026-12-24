---
name: Multi-Host Plugin Lifetimes
overview: Extract an application-owned PluginSet from Host. Share loaded Plugins, discard load reports independently, and serve model-independent help directly from the set.
todos:
  - id: contract
    content: Coordinate the 0.12 contract, version requirements, scope handles and Plugin-level help.
    status: pending
  - id: set
    content: Extract PluginSet and its builder, rename private Packs to PackSet, separate reports and implement direct help.
    status: pending
  - id: scopes
    content: Bind Host attachments and execution state to the existing Pack lifecycle.
    status: pending
  - id: agent
    content: Share approved Plugin sets in Agent and keep prompt lookup, resources and journals request-local.
    status: pending
  - id: verify
    content: Verify ownership, isolation, metadata and teardown across all consumers.
    status: pending
isProject: false
---

# Multi-Host Plugin lifetimes

**The application owns `Arc<PluginSet>`.** It loads each Plugin once, shares the set with Hosts and can discard diagnostics immediately. Each Host attaches once per Plugin. Each execution gets one Plugin run shared by that Plugin's Packs. Concurrent executions of the same parsed prompt get distinct state.

The Host authorizes access. The Plugin chooses its own limits per process, Host, credential, prompt or any combination. For example, Web can share quota and cooldown for the same Brave key across Hosts and executions.

The Rust below shows proposed declarations, not implementations. Unchanged bodies, derives and unrelated fields are omitted. The SDK's `Plugin` is a trait; Core's `Plugin` is the loader's owner of a live instance.

## 1. Core: extract PluginSet from Host

Move the ordered installation steps out of [HostBuilder](runvil-core/crates-harness/harness-runner/src/host.rs) into `PluginSetBuilder` in `harness-runner`. Reuse `Step`, `Install` and the [loader](runvil-core/crates-harness/harness-plugin-loader/src/plugin.rs). Keep three distinct stages:

- [PackRegistry](runvil-core/crates-engine/runvil-plugin/src/registry.rs) is the public, mutable registration interface in `runvil-plugin`. It validates names, reserved IDs, duplicate precedence and unavailable entries.
- [PackSet](runvil-core/crates-harness/harness-runner/src/packs.rs) is the **existing private `Packs` type renamed**. `PackSet::new` consumes the registry once, adds the Harness built-ins and freezes the accepted definitions and bindings. Update internal callers, tests and docs. `PluginSetBuilder` already coordinates construction.
- `RunPacks` keeps its name. It holds the actual Pack instances, catalog, roster, preludes and shared Plugin run handles for one execution.

```rust
pub struct PluginSetBuilder { steps: Vec<Step> }
pub struct PluginSet {
    plugins: Vec<Arc<Plugin>>,
    packs: PackSet,
}
impl PluginSet {
    pub fn builder() -> PluginSetBuilder;
    pub fn plugins(&self) -> &[Arc<Plugin>];
    pub fn packs(&self) -> impl Iterator<Item = &PackInfo>;
    pub fn help(&self, scopes: &[HelpScope<'_>]) -> Result<String, Error>;
}
impl PluginSetBuilder {
    pub fn with_plugin(self, entry: PluginEntry) -> Self;
    pub fn with_loaded_plugin(self, plugin: Arc<Plugin>) -> Self;
    pub fn with_plugin_file(self, path: impl Into<PathBuf>) -> Self;
    pub fn with_plugin_dir(self, directory: impl Into<PathBuf>) -> Self;
    pub fn with_rust_plugin(self, install: impl FnOnce(&mut PackRegistry) -> Result<(), Error> + Send + 'static) -> Self;
    pub fn build(self) -> (Arc<PluginSet>, Vec<PluginReport>);
}
pub struct PluginReport { loaded: Vec<PluginInfo>, failures: Vec<Error> }
pub struct PluginInfo { name: String, version: String, source: PluginSource }
```

`build` executes each step in order. Separate the loader's successful handles from `PluginReport::record`. Retain each accepted Plugin in the set even if it offers zero Packs. Keep one disposable report per step, including partial failures. The reports contain owned metadata and errors. Move consumers of `Host::plugin_reports()` to the build result.

Split loading from registration. Materialize validated `PackInfo` descriptors once per load. `with_loaded_plugin` registers those descriptors in another authorized set through the same checks, preserving step order and first-wins behavior without reopening a library or calling `RV_PLUGIN_LOAD` again. Each set assigns its own slots. Native Rust installers still receive `&mut PackRegistry`.

### Host

```rust
pub struct Host {
    plugins: Arc<PluginSet>,
    attachments: HostAttachments,
    prompts: Arc<dyn PromptFinder>,
    resources: HostResources,
}
pub struct HostBuilder {
    plugins: Arc<PluginSet>, prompts: Arc<dyn PromptFinder>, resources: HostResources,
}
impl HostBuilder {
    pub fn with_plugins(self, plugins: Arc<PluginSet>) -> Self;
    pub fn with_resources(self, resources: HostResources) -> Self;
    pub fn build(self) -> Arc<Host>;
}
impl Host {
    pub fn builder(prompts: Arc<dyn PromptFinder>) -> HostBuilder;
    pub fn parse(&self, name: &str) -> Result<Arc<Prompt>, Error>;
    pub fn parse_with(&self, finder: &dyn PromptFinder, name: &str) -> Result<Arc<Prompt>, Error>;
}
```

```rust
let (plugins, reports) = PluginSet::builder().with_plugin_dir("plugins").build();
check_reports(&reports)?; // Application policy.
drop(reports);
let host = Host::builder(prompts).with_plugins(Arc::clone(&plugins)).build();
```

The default set supplies the existing built-ins. `Host::packs` and `Host::help` can delegate to the set. `parse` delegates to `parse_with` using the default finder. The request finder resolves root and linked prompts before `RunSetup` exists. Check declarations against installed Packs and Host attachment failures.

### Harness

[Harness and RunSetup](runvil-core/crates-harness/harness-runner/src/harness.rs). **The Harness object stays exactly as it is.** It already represents one execution. Its private `prepare` path changes, not its fields, constructor, control or result.

```rust
pub struct Harness {
    host: Arc<Host>, prompt: Arc<Prompt>, setup: RunSetup,
    control: RunControl, ended: EndOnDrop,
}
impl Harness {
    pub fn new(host: Arc<Host>, prompt: Arc<Prompt>, setup: RunSetup) -> Harness;
    pub fn control(&self) -> RunControl;
    pub async fn run(self) -> Result<RunReport, Error>;
}

pub type PackWrapper = Arc<dyn Fn(&PackId, Arc<dyn Pack>) -> Arc<dyn Pack> + Send + Sync>;
pub struct RunSetup {
    // Existing recorder, broker, timer, VFS, model, argument and policy fields stay.
    pub resources: Option<HostResources>,         // new
    pub pack_wrapper: Option<PackWrapper>,        // new
}
impl RunSetup {
    pub fn resources(self, resources: HostResources) -> Self;
    pub fn pack_wrapper(self, wrapper: PackWrapper) -> Self;
}
```

Both additions default to `None`. An explicit resource set replaces the Host defaults, even when empty. The wrapper decorates each successfully created application Pack before readiness, leaving Harness built-ins alone. Update exhaustive `RunSetup` literals and the [facade](runvil-core/crates-harness/runvil/src/lib.rs).

## 2. Plugin authors: two optional Rust traits

[SDK](runvil-plugin-api/crates/runvil-plugin-sdk/src/lib.rs). Keep `Plugin::load`, `new_pack`, `tool_help`, the constants and the existing [Pack trait](runvil-plugin-api/crates/runvil-plugin-sdk/src/pack.rs). Add two default methods. Only Plugins opting into scoped state implement the extra traits.

```rust
pub trait Plugin: Send + Sync + Sized + 'static {
    const NAME: &'static str;
    const VERSION: &'static str;
    const PACKS: &'static [PackInfo] = &[];
    fn load() -> Result<Self, Refusal>;
    fn new_pack(&self, pack: &str) -> Result<Box<dyn Pack>, Refusal>; // keep existing default
    fn tool_help(&self, pack: &str, tool: &str) -> &str;             // keep existing default
    fn attach_host(&self) -> Result<Option<Box<dyn PluginHost>>, Refusal> { Ok(None) }
    fn tools(&self, pack: &str) -> Vec<ToolInfo> { Vec::new() }
}
pub trait PluginHost: Send + Sync + 'static {
    fn begin_run(&self) -> Result<Box<dyn PluginRun>, Refusal>;
}
pub trait PluginRun: Send + Sync + 'static {
    fn new_pack(&self, pack: &str) -> Result<Box<dyn Pack>, Refusal>;
}
```

`None` preserves today's `Plugin::new_pack` path. Otherwise the same `PluginRun` makes all of that Plugin's Packs in one execution. Children clone only the parent data they need through `Arc<T>`. Ordinary `Drop` handles cleanup. `Pack::call`, render, open and cancellation stay intact.

### Help before any Host exists

Expose the existing [help renderer](runvil-core/crates-harness/harness-runner/src/help.rs) through `PluginSet::help`. Replace `pack_tools`'s factory invocation with a schema query on the loaded Plugin. Append `add_tool` to `RvPackHelpArgs` using the signature and validation from `RvPackNewArgs`. An empty tool name requests Pack help and generic schemas; a named request returns the existing tool notes.

For native Rust Packs, add `PackFactory::tool_info(&self, id: &PackId) -> Result<Vec<ToolInfo>, Error>` beside `help` and `tool_help`, defaulting to an empty list. Supply descriptors for built-ins and CLI documentation directly. Both paths must work when `new_pack` would refuse or panic.

Share schema constructors between `Plugin::tools` for documentation and `Pack::tools` for execution. Update each shipped Plugin so static schemas remain visible. A dynamic Pack can describe its capabilities in prose. Help uses neither an attachment nor a run, Pack instance, model selection or render call.

Document this rule at `PackInfo::help`, `Pack::render` and `RV_PACK_HELP`, including the generated header and [Plugin API guidance](runvil-plugin-api/AGENTS.md): **Describe capabilities independently of the model. At render time a Plugin may shorten tool descriptions for a smaller context window or adapt metadata to the model.** Keep the catalog schema for a retained name. Render-only names are model-specific. Keep the existing requirement for an offered catalog tool, which may be `model_only_call`. Render generic Pack prose under a suitable heading instead of labeling it all as prelude documentation.

## 3. C contract expressed in Rust

[runvil-plugin-sys](runvil-plugin-api/crates/runvil-plugin-sys/src/lib.rs), version 0.12. Keep verbs 1 through 9 and the existing `RvCall` prefix. `RvHost` still reports ABI version information.

```rust
pub const RV_HOST_ATTACH: RvVerb = 10;
pub const RV_HOST_DETACH: RvVerb = 11;
pub const RV_RUN_BEGIN:   RvVerb = 12;
pub const RV_RUN_END:     RvVerb = 13;

#[repr(C)]
pub struct RvCall {
    pub size: u32, pub verb: RvVerb, pub host: *const RvHost,
    pub plugin: *mut c_void, pub pack_run: *mut c_void,
    pub args: *const c_void, pub tool_call: *mut c_void,
    pub plugin_host: *mut c_void,                 // new
    pub plugin_run: *mut c_void,                  // new
}
#[repr(C)]
pub struct RvAttachArgs {
    pub size: u32, pub reserved: u32, pub ctx: *mut c_void,
    pub refuse: unsafe extern "C" fn(*mut c_void, RvStr) -> RvStatus,
}
#[repr(C)]
pub struct RvRunBeginArgs {
    pub size: u32, pub reserved: u32, pub ctx: *mut c_void,
    pub refuse: unsafe extern "C" fn(*mut c_void, RvStr) -> RvStatus,
}
// Append to RvPackHelpArgs after set_help:
pub add_tool: unsafe extern "C" fn(*mut c_void, *const RvToolInfo) -> RvStatus,
```

- The Plugin allocates and frees its state. The loader returns the same opaque pointers on each applicable verb, including render, open, tool steps, cancel and delete. The [SDK dispatcher](runvil-plugin-api/crates/runvil-plugin-sdk/src/entry.rs) boxes sized holders around trait objects so each C handle is one thin pointer. Validate size and version first.
- `RV_PACK_HELP` receives only the loaded Plugin context. `RV_PACK_NEW` always means execution. Stateless hooks may return null. Track successful scopes by lifecycle, independently of pointer values. End and detach take no arguments.

## 4. Core internals: ownership and dispatch

[Loader](runvil-core/crates-harness/harness-plugin-loader/src/plugin.rs) and [Pack handles](runvil-core/crates-harness/harness-plugin-loader/src/pack.rs). `PluginSet` owns each `plugin` pointer through the existing `Plugin` and `Instance`. Keep the pointer in `Instance`. Retain `Arc<Plugin>` because [native Lua callbacks](runvil-core/crates-harness/harness-plugin-loader/src/lua.rs) and pending calls must keep library code alive. Move `HostResources` off `Plugin`.

```rust
pub struct Plugin {
    name: String, version: String, source: PluginSource,
    packs: Vec<PackInfo>, instance: Instance, slots: Slots,
}
struct Instance {
    entry: PluginEntry, plugin: *mut c_void,
    _ctx: Box<Session>, _library: Option<libloading::Library>,
}
struct Attachment { plugin: Arc<Plugin>, plugin_host: *mut c_void }
struct RunHandle { host: Arc<Attachment>, plugin_run: *mut c_void, resources: HostResources }
struct PackHandle { run: Arc<RunHandle>, instance: *mut c_void }
```

- `PluginSet` retains the load between Hosts. `HostAttachments` holds each successful attachment or its refusal, including Plugins offering zero Packs. `RunPacks` retains the Plugin runs. A Pack keeps its parent run alive through `PackHandle`; a pending call retains its Pack.
- Drain or cancel calls, delete Packs, end runs, detach Hosts, then unload on the final reference to each Plugin. Preserve the load context, library and wake storage through unload. Pair every successful construction with one teardown, including partial failures. One Host can detach while another continues.

### Typed Pack creation

Keep `PluginSlot` and `PackBinding` private to `harness-runner`. Preserve [PackFactory](runvil-core/crates-engine/runvil-plugin/src/pack.rs) and the public `PackRegistry::into_entries` result used by [native callers](runvil-core/crates/plugin-mcp/tests/it/support.rs). Expose `Attachment` and `RunHandle` to the runner as opaque loader types with safe operations; their raw fields stay inside the loader.

```rust
struct PluginSlot(usize); // Index in this immutable set.
enum PackBinding { Rust(Arc<dyn PackFactory>), Plugin(PluginSlot) }
struct Installed { id: PackId, info: PackInfo, binding: Result<PackBinding, String> }
struct HostAttachments(Vec<Result<Arc<Attachment>, Error>>);
struct PluginRuns(Vec<Option<Result<Arc<RunHandle>, Error>>>);
// RunPacks keeps its usable Packs, roster, catalog and preludes, plus:
plugins: PluginRuns,
```

During construction, record the originating slot only for an accepted `EntryPackFactory`. Match the actual winning registration when consuming the registry, not just a Pack name or vendor. A rejected duplicate or a replaced factory must never inherit another Plugin's slot. Resolve the binding once in `PackSet::new` and discard the temporary association. Preserve unavailability errors and ordering. Reuse the loader's Pack creation logic with the selected `RunHandle` and Pack name.

`prepare` supplies the Host attachments and fresh `PluginRuns` to `PackSet::snapshot` and `make`. Begin lazily at the first eligible Pack and remember success or refusal for that slot. Preserve current selection, panic isolation and readiness. [Steps::new](runvil-core/crates-harness/harness-plugin-loader/src/call.rs) reads the run's authorized resources at call start and uses the loaded Plugin's wake slots.

## 5. Agent and journal

[SharedRuntime](runvil-agent/crates/agent-host/src/runner/broker.rs), [discovery](runvil-agent/crates/agent-host/src/plugins.rs), [runner](runvil-agent/crates/agent-host/src/runner.rs) and [Session](runvil-core/crates/runvil-journal/src/session.rs):

```rust
pub struct SharedRuntime {
    // Existing pacers, proxy settings and journal locks stay.
    plugins: Arc<PluginSets>,
    hosts: Arc<HostCache>,
}
struct Selection { files: Vec<DiscoveredPluginFile>, load_builtins: bool }
struct HostKey { scope: HostScopeId, selection: Selection }
fn build_host(plugins: Arc<PluginSet>) -> Arc<Host>;
impl Session { pub fn pack_wrapper(&self) -> PackWrapper; }
```

Agent owns one load per Plugin identity for the process lifetime. Keep the common set alive between Hosts. For overlapping selections, reuse `Arc<Plugin>` through `with_loaded_plugin`. Serialize concurrent first loads by canonical library identity or registered linked entry. Report conflicting versions and run foreign code outside cache locks.

Pass the same application owner through [CLI help, execution and retry](runvil-agent/crates/runvil-agent/src/main.rs), [existing daemon help and check handlers](runvil-agent/crates/agent-mcp/src/tools.rs) and [jobs](runvil-agent/crates/agent-mcp/src/jobs.rs). Today only `execute_shared` takes the runtime. All help paths call `PluginSet::help` directly.

Preserve discovery order, explicit allowlists, built-in policy and shadow diagnostics. Authorize before reuse. Inspect build reports once, then retain only accepted metadata and necessary warnings. A trusted application owner creates `HostScopeId` and closes the scope. Match Hosts on both scope and selection. When scope is uncertain, share only the approved Plugin set and create a private Host. Closing a scope prevents new work on it and releases its cached Hosts; active runs keep their attachments until drained.

`parse_with_host` calls `parse_with` with the request finder. Keep credentials, working directory, recorder and journal session request-local. Replace Agent's build-time `session.wrap_packs` step with the `RunSetup` wrapper. Reuse [JournalPack](runvil-core/crates/runvil-journal/src/packs.rs) exactly once per instance. Preserve standalone registry consumers and replay behavior.

## 6. Order and verification

1. Freeze the ABI. Bump `runvil-plugin-sys`, `runvil-plugin-sdk`, ABI constants and consumer requirements to 0.12 together, including fixtures and Bashkit. A 0.11 requirement rejects a local 0.12 patch. Verify one `runvil-plugin-sys` source throughout each graph. Generate the header with `cargo xtask header` and update [layout tests](runvil-plugin-api/tests/c-layout/src/lib.rs).
2. Implement SDK and loader in parallel against the same two-Pack fixture. Extend [SDK test support](runvil-plugin-api/crates/runvil-plugin-sdk/src/testing.rs). Test wrong-version rejection and linked and dynamic loading. Verify native and linked duplicate registrations in both orders, unavailable Packs, and reuse of a loaded Plugin at a different slot in a second set.
3. Drop reports immediately, including for a zero-Pack Plugin. Query index, Pack and tool help before creating a Host. Assert zero attachments, run begins, Pack creations and renders. Confirm native and linked schemas remain visible when execution factories refuse. Verify shorter descriptions for a small model leave generic help unchanged.
4. Exercise two Hosts, two executions per Host and two Packs per execution: **1 load, 2 attachments, 4 begins, 8 Pack creations**. Check reverse counts, concurrent first load, a gap between Hosts, refusals, pending cancellation and late wakes. Retaining a report past set teardown must not delay unload. Test these counts on the fixture independently of help queries.
5. Exercise help, check, retry and run through one owner. Close one of two scopes with identical selections during an active run. Verify independent teardown, different prompt directories, isolated resources and journals. Update the facade listing, run `cargo local-check-all` and `cargo local-test-all` from Agent, then update Git pins and verify pinned builds in dependency order before publication.

MCP implementation, credential redesign and Brave proxy removal remain separate work.