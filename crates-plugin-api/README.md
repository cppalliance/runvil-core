# runvil-plugin-api

The contract between a runvil Host and its Plugins: a C header, the raw Rust mirror of it, and a safe Rust SDK on top. A Plugin depends on this repository alone, never on the Engine or the Harness.

| Piece | What it is | Who uses it |
|---|---|---|
| `crates/runvil-plugin-sys/include/runvil_plugin.h` | The C contract, generated from the Rust source | C, C++, and other non-Rust Plugins |
| `runvil-plugin-sys` | Raw `#[repr(C)]` types and constants, the source the header is generated from | The Harness's loader, and Rust Plugins that want no SDK |
| `runvil-plugin-sdk` | Safe `Plugin` and `Pack` traits, optional `PluginHost` and `PluginRun` traits, the C entry point, `export_plugin!`, and a fake Host for tests | Most Rust Plugins |

## Configuration and catalog preparation

Every `RvCall` carries `resources`: the Host's environment as UTF-8 JSON object text (`"{}"` when empty), lent only for that entry call. Every trusted Plugin can read it across load, attachment, run start, Pack creation, preparation, rendering, and tool invocation. Parse only the entries you use and keep resources out of errors and `Debug` output. Restore, replay, help, and teardown receive `"{}"`.

A static Pack implements `tools` and is ready immediately. A Pack with a dynamic catalog returns a future from `prepare`. Wait for initial discovery when required, take only complete listings for extras, and reconstruct a recorded catalog without I/O on restore. Publish public metadata only. The Host polls `RV_PACK_PREPARE` after a pending creation and calls `RV_PACK_DELETE` even if it cancels the wait.

## What a Plugin does

A Plugin loads once, names itself and inserts its Packs. The application can query help immediately and share that load across Hosts. Each Host attaches once. Each execution that uses the Plugin starts a separate run shared by that Plugin's Packs, even when the same prompt runs twice at the same time.

| Verb | When the Host sends it |
|---|---|
| `RV_PLUGIN_LOAD` | Once per load, before any Host attaches |
| `RV_PACK_HELP` | On the loaded Plugin, for Pack prose and generic schemas or one tool's notes |
| `RV_HOST_ATTACH` | Once per Host, even for a Plugin with zero Packs |
| `RV_RUN_BEGIN` | Once per execution at the first eligible Pack of this Plugin |
| `RV_PACK_NEW` | Once per Pack in the execution, to create it and list its tools immediately or return `RV_PENDING` |
| `RV_PACK_PREPARE` | Immediately after pending creation, then after each wake until the instance publishes its catalog or refuses |
| `RV_PACK_OPEN` | When a section VM opens the Pack's native prelude |
| `RV_PACK_RENDER` | When a section entry's first model round is about to show its tools, once for each of the section's two sets of tools that holds a tool of the Pack |
| `RV_PACK_OBSERVE_REPLAY` | Once per accepted answer to a catalog tool that opted into replay observation |
| `RV_TOOL_CALL` | Once for each step of a tool call, until a step ends the call |
| `RV_TOOL_CANCEL` | When the Host abandons a call between two steps |
| `RV_PACK_DELETE` | When abandoning preparation or after the last call and render finish |
| `RV_RUN_END` | After the execution releases the Plugin's Packs |
| `RV_HOST_DETACH` | After all runs on the attachment end |
| `RV_PLUGIN_UNLOAD` | When the last holder of the Plugin drops it |

## Writing a Plugin in Rust

`Cargo.toml`:

```toml
[package]
name = "acme-plugin"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
runvil-plugin-sdk = { git = "https://github.com/cppalliance/runvil-plugin-api", version = "0.16" }
serde_json = "1"

[dev-dependencies]
runvil-plugin-sdk = { git = "https://github.com/cppalliance/runvil-plugin-api", version = "0.16", features = ["test-support"] }
```

`src/lib.rs`:

```rust
use runvil_plugin_sdk::{
    BoxFuture, Pack, PackInfo, Plugin, Refusal, ToolCall, ToolError, ToolInfo, ToolOutput,
    export_plugin,
};

#[derive(Debug)]
pub struct Acme;

impl Plugin for Acme {
    const NAME: &'static str = "acme";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PACKS: &'static [PackInfo] =
        &[PackInfo::new("acme/hello").description("Greets whoever runs the prompt")];

    fn load(_resources: &str) -> Result<Acme, Refusal> {
        Ok(Acme)
    }

    fn new_pack(&self, _pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        Ok(Box::new(Greeter))
    }

    fn tools(&self, _pack: &str) -> Vec<ToolInfo> {
        greeting_tools()
    }
}

fn greeting_tools() -> Vec<ToolInfo> {
    vec![ToolInfo::new(
        "greet",
        "Returns a greeting.",
        serde_json::json!({"type": "object", "properties": {}}),
    )]
}

struct Greeter;

impl Pack for Greeter {
    fn tools(&self) -> Vec<ToolInfo> {
        greeting_tools()
    }

    fn call<'a>(&'a self, _call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async { Ok(ToolOutput::trusted("Hello.")) })
    }
}

export_plugin!(Acme);
```

`cargo build --release` writes `acme_plugin.dll` (Windows), `libacme_plugin.so` (Linux), or `libacme_plugin.dylib` (macOS) to `target/release`. That one file goes in the Host's Plugin directory. `examples/hello-plugin` is a complete Plugin with tests.

- The Plugin's name and version, and the name and description of each Pack, are checked when the Plugin is compiled: one the Harness would reject fails the build, with a message naming the rule.
- The Pack's name is a vendor and a Pack id joined by `/`. A prompt reaches the tool above as `hello/greet`, the Pack id and the tool's name. A model calls it by its wire name, which is `hello_greet` unless `ToolInfo::with_wire_name` sets another.
- `ToolInfo` holds the tool's `input_schema` (and optional `output_schema`) as `serde_json::Value`, along with optional title, MCP hints, and execution flags, and crosses the C ABI as compact JSON text inside `RvToolInfo`. Tool call arguments cross as JSON text, which a Plugin parses from `call.arguments()`.
- `call.caller()` says whether a model round (`Caller::Model`) or a section's Lua script (`Caller::Script`) asked for the call. `call.section()` names the section that made the call, `call.entry()` is the section entry (`sys.id`) when the Host names one, and `call.model()` is the JSON text describing the model of the round that asked for the call, or `None` on a script call.
- `call.resources()` is what the Host offers every Plugin, such as the address and the key of a service: the JSON text of an object keyed by resource name, as it was when the call started, and `{}` when the Host offers nothing. A Plugin parses it the same way. It can hold a key, so no `Debug` in the SDK prints it, and a Plugin puts none of it in an output or a failure.
- A tool call is a future the Host polls once per step. A `Pending` parks the call, and the Host sends the next step when the future's waker is woken. So a call may wait on a waker like any Rust future: on a timer, a channel, or a task on a runtime the Plugin owns. A future that returns `Pending` without arranging a wake, and without a file or permission request, parks for good. A call that does a long job awaits `next_step()` every so often, which ends the step and wakes the call for the next one, so that no step works for long and the Host can abandon the call between two steps.
- A tool reaches the files of its run through its `ToolCall`. `stat`, `list`, `read`, and `read_range` read them, and `write`, `append`, `mkdir`, `remove`, `rename`, and `copy` change them. Each returns a future, as in `call.read(path).await`. Awaiting it ends the step with a request to the Host, and a later step goes on with the answer, so the run's policy applies to every operation. An operation that fails resolves to a `FileError` with a kind and the Host's words for what went wrong, and the call goes on, so the tool decides what the model reads. An answer comes only with a step, so a file method is awaited inside the future that `Pack::call` returns. A file future gets its answer only when a step polls it, so it does not work inside a set that polls a child only after that child's waker fired, such as `FuturesUnordered`.
- A tool that changes files says so with `ToolInfo::with_changes_files(true)`. Of the calls one reply of a model asks for, the Host runs a call of such a tool by itself, so two changes of one reply happen in the order the reply lists them.
- A panic during load, attachment, run creation, Pack creation, help or rendering reaches the Host as a refusal. A panic in a tool call ends that call as a failure.

### Approval and progress

Describe the attempt after validating the arguments and before doing the work:

```rust
call.request_permission(|| {
    PermissionRequest::new("files.search", directory)
        .detail("Text to find", pattern)
        .detail("Files to include", file_filter)
}).await?;
```

The Host chooses review at the start of each call. By default the SDK skips the closure and continues in the same step. With review enabled, `?` stops the tool on denial, invalid input or a lost decision. Approval covers one attempt under the existing access policy. Check that the target still matches before acting. Keep credentials out of the request and progress.

Use `call.emit(&format!("{searched} files searched\n"));` before yielding. The SDK combines up to 65,536 bytes of UTF-8 per step, including the final step. The Host may drop updates. Return the complete `ToolOutput` as usual.

Run the [review example](crates/runvil-plugin-sdk/examples/review.rs) with `cargo run -p runvil-plugin-sdk --features test-support --example review`. The fake Host uses `with_approval` to deny one search and allow the next, and `with_output` to show progress. Each option works independently.

### Choosing where state lives

`Plugin::load` creates state shared across Hosts, such as a connection pool. The default `Plugin::attach_host` returns `Ok(None)` so execution uses `Plugin::new_pack` as in the example. To keep separate Host and execution state, return `Ok(Some(host))` and implement two traits:

- `PluginHost::begin_run(&self, resources: &str) -> Result<Box<dyn PluginRun>, Refusal>` creates one run on this attachment. A refusal applies to this Plugin's Packs in this execution.
- `PluginRun::new_pack(&self, pack: &str, resources: &str) -> Result<Box<dyn Pack>, Refusal>` creates an instance for each requested Pack. A refusal affects that Pack.

Both traits require `Send + Sync + 'static`. Clone only the parent data each child uses through `Arc<T>`. Use `Drop` for cleanup. One Host can detach while another continues. See the [two-Pack fixture](crates/runvil-plugin-sdk/tests/lifetimes.rs) for an example.

### Help before execution

Describe capabilities independently of the model. Put Pack capabilities and prelude guidance in `PackInfo::help`, generic schemas in `Plugin::tools(&self, pack: &str) -> Vec<ToolInfo>` and per-tool notes in `Plugin::tool_help`. The default schema list is empty. Share schema constructors with `Pack::tools` when the catalog is static. A dynamic Pack can explain its capabilities in prose.

At render time a Plugin may shorten tool descriptions for a smaller context window or adapt metadata to the model. Rendering requires an offered catalog tool, which may set `model_only_call`. A retained name keeps its catalog input schema. Render-only names are model-specific.

### Catalog tools and model-facing tools

A tool a Pack lists when its instance is made, with `Pack::tools`, is a **catalog tool**. A prompt's Lua can call it by its id, such as `fs/edit`, unless it sets `model_only_call`. A section offers it to a model with `tools.offer("fs/edit")` or offers the whole Pack with `tools.offer("fs")`. Its input schema stays fixed for the run.

Models are trained on particular tool shapes. A Claude model expects a string-replace tool, and an OpenAI model expects a tool that takes a diff. A section is one heading of a prompt, a section entry is one run of it, and its tools come in two sets: the ones every round of the section sends, and the ones the model finds through two discovery tools. A Pack shows each model the shape it was trained on with `Pack::render`, which the Host calls when a section entry's first model round is about to advertise its tools. `render` gets the section entry, the model as JSON text, and the catalog tools the section offered, and returns the tools the model is shown. The Host keeps that answer for the whole section entry.

- A tool the Pack leaves out of the answer is not shown to the model.
- A tool the Pack lists under the `name` of an offered tool is that catalog tool. It may take another `wire_name`, `description`, or metadata, and its `input_schema` stays equal to the offered schema. So one catalog name always means one input schema, and Lua can still call the tool by its id.
- A tool the Pack lists under a name that no tool of its catalog has is a **model-facing tool**. Only a model calls it, and no script can name it. It is how a model sees another `input_schema` than the catalog's: the Pack lists it under a name of its own, and `Pack::call` answers its calls by that name. A catalog tool the section did not offer in this set may not be listed under its own name.

For example, a Pack `acme/fs` lists the catalog tool `edit`, which takes `path`, `old`, and `new`. For a Claude model it renders `edit` out and lists a model-facing tool `str_replace` with the wire name `str_replace_based_edit_tool` and the parameters that model was trained on. For an OpenAI model it lists `apply_patch`, with one parameter that holds a diff. Every other model sees `edit` as it is, which is the default. A model-facing tool that changes files says so with `ToolInfo::with_changes_files(true)`, because the Host does not copy that flag from the catalog.

```rust
fn render(&self, cx: &RenderContext<'_>, offered: Vec<ToolInfo>) -> Result<Vec<ToolInfo>, Refusal> {
    let model = serde_json::from_str::<serde_json::Value>(cx.model).unwrap_or_default();
    if !model["name"].as_str().unwrap_or_default().contains("claude") {
        return Ok(offered);
    }
    let mut shown: Vec<ToolInfo> = offered.into_iter().filter(|tool| tool.name != "edit").collect();
    shown.push(
        ToolInfo::new("str_replace", "Replace one exact string in a file.", str_replace_schema())
            .with_wire_name("str_replace_based_edit_tool")
            .with_changes_files(true),
    );
    Ok(shown)
}
```

`str_replace_schema()` returns the `serde_json::Value` object for that tool's input schema. A prompt names catalog ids only, and its prose describes a tool by what it does and not by the name a model sees. A prompt that offers a Pack trusts that Pack's render to choose the model-facing tools, so a Plugin that needs a prompt to offer reading without editing inserts two Packs.

### Testing

With `test-support` on, `runvil_plugin_sdk::testing` is a fake Host that speaks the contract to the Plugin's entry point and checks every call the Plugin makes back the way the Harness does:

```rust
let loaded = testing::load::<Acme>().unwrap();
let documented = loaded.pack_tools("acme/hello").unwrap();
let host = loaded.attach_host().unwrap();
let run = host.begin_run().unwrap();
let pack = run.new_pack("acme/hello").unwrap();
assert_eq!(documented, pack.tools());
assert_eq!(pack.call("greet", "{}"), Ok(Ok(ToolOutput::trusted("Hello."))));
```

`Loaded::pack_help`, `Loaded::pack_tools` and `Loaded::tool_help` work directly on the load. `Loaded::new_pack` is shorthand for a private attachment and run. To test sharing, reuse the same `Attachment` across executions and the same `Run` for each execution's Packs.

`load` returns the Plugin's name, version, and Packs, or the failure the Harness would report. `new_pack` returns one run's instance with its tools. `call` runs a tool call to its end as the Harness does: it sends a step, and after each step that parks the call it waits until the Plugin has woken the call, or goes on at once when the step made a file or permission request. A call that nothing wakes fails its test after 60 seconds, with a sentence that says so, and does not hang it. `start` hands back a `Call` whose caller, section, entry, and model a test can set with `with_caller`, `with_section`, `with_entry`, and `with_model` before calling `run`, or whose steps the test sends one at a time with `step`, and `wait` blocks until the call is due its next one. Dropping each value sends the verb that frees what it stands for.

Every call is lent `{}` as the Host's resources, unless `with_resources` gives the run another text:

```rust
let resources = r#"{"acme/search":{"url":"http://127.0.0.1:9/search"}}"#;
let pack = loaded.new_pack("acme/hello").unwrap().with_resources(resources);
```

A tool that reads or changes files works on a `Files` tree held in memory:

```rust
let files = Files::new()
    .file("/notes/a.md", "one\ntwo\n")
    .fails("/secret", FileError::new(FileErrorKind::Denied, "the mode allows only /notes"));
let pack = loaded.new_pack("acme/notes").unwrap().with_files(files);
pack.call("save", r#"{"path":"/notes/b.md","text":"three\n"}"#).unwrap();
assert_eq!(pack.files().read("/notes/b.md", 0, u64::MAX), Ok(b"three\n".to_vec()));
```

`file` and `dir` add a node and every directory on the way to it, and `fails` makes every operation on a path fail with the error given, a change included, as a path the run's policy denies does. A path that fails has nothing under it: `fails` refuses a directory that has entries, because those entries would stay readable, and a change that would make something under it fails with the same error. The calls of one `PackRun` share the tree, and `PackRun::files` lends it to the test, which reads what a call left there. The fake Host performs a file request on the tree once the step that made it has returned, and lends the call's next step the answer.

A Pack that renders is tested with `PackRun::render(entry, model, offered)`, which sends `RV_PACK_RENDER` with the tools the section offered and returns the tools the model is shown:

```rust
// `Fs` is a Plugin that inserts the Pack `acme/fs` and renders as above.
let loaded = testing::load::<Fs>().unwrap();
let pack = loaded.new_pack("acme/fs").unwrap();
let shown = pack.render("entry-1", r#"{"name":"claude-x"}"#, pack.tools()).unwrap();
assert_eq!(shown[0].wire_name.as_deref(), Some("str_replace_based_edit_tool"));
```

It checks each listed tool as the Harness does, and then the render as a whole: a catalog tool must keep its offered `input_schema` (compared as JSON values, matching the Harness), a tool of the instance the section did not offer in this set may not be listed, and no two tools may show one wire name. A broken rule is a `Failure::Rejected` whose text names the tool. A render that lists the offered `ToolInfo` with another wire name, description, or metadata passes. A model-facing tool that a render listed is then called with `PackRun::call` under the name it was listed under, as a model calls it.

### Linked and library builds of one Plugin

A Host can also link a Plugin crate in and pass `runvil_plugin_sdk::entry::<Acme>` to `PluginSetBuilder::with_plugin`. Two linked Plugins that both export `runvil_plugin` cannot share one binary, so a crate built both ways puts `export_plugin!` behind a feature of its own, as `examples/hello-plugin` does with `dll`.

## Rebuilding private state on replay

Use `ToolInfo::with_observe_replay(true)` on a catalog tool whose recorded answers rebuild state for later live calls. Leave it off for reads. The Host returns the saved output and trust unchanged. It calls the observer once per accepted answer in answer order, including errors and drops. Rendered aliases cannot opt themselves in.

For example, a Pack that keeps a list of accepted additions can share this admission path with its live tool.

```rust
fn observe_replay(&self, call: ReplayCall<'_>) -> Result<(), Refusal> {
    match call.outcome {
        ReplayOutcome::Success { text, .. } => self.restore_add(call.arguments, text),
        ReplayOutcome::Error { .. } | ReplayOutcome::Dropped => Ok(()),
    }
}
```

The strings borrow the Host's record for this call. Copy any data needed by a background worker before returning. The observer gets no live file desk, resources, or reply channel. Keep it synchronous and bounded. A refusal, a panic or a missing observer stops reconstruction. Exercise this path using `testing::PackRun::observe_replay` on a fresh instance.

In C, `RvPackObserveReplayArgs` carries the original tool, arguments, caller, section, entry, model and a pointer to the saved `RvToolResult`. A null result means the call was dropped. Return `RV_OK` on success or invoke `refuse` on the calling thread.

## Writing a Plugin in C or C++

`RvCall` appends `plugin_host`, `plugin_run`, and `resources` after `tool_call`. The Plugin owns the state handles; `resources` is lent only for the entry call as UTF-8 JSON object text (`"{}"` when empty, or on restore, replay, help, and teardown). `RvLoadArgs.reserved_credentials`, `RvAttachArgs.reserved_settings`, and `RvToolCallArgs.reserved_resources` are retired zeroed slots that preserve field positions. `RV_HOST_ATTACH` takes `RvAttachArgs` and may set `plugin_host`. `RV_RUN_BEGIN` takes `RvRunBeginArgs` and may set `plugin_run`. Each has its own `ctx` and `refuse`. The Host returns these pointers on Pack creation, render, open, tool steps, cancellation and deletion. Every successful begin gets one `RV_RUN_END` and every successful attachment gets one `RV_HOST_DETACH`, even for NULL state. Both teardown verbs take NULL `args`.

`RV_PACK_HELP` uses only `plugin`. An empty `RvPackHelpArgs.tool` requests Markdown through `set_help` and generic schemas through `add_tool`, with the same validation as Pack creation. A named tool requests only its Markdown notes.

Include `runvil_plugin.h` and define `RvStatus runvil_plugin(RvCall *call)`. The header's opening comment is the whole contract: the verbs, who calls what on which thread, and what the Plugin must free on every path. The functions a Plugin may call back come with the verb they serve, in its arguments struct behind `call->args` (an `RvLoadArgs` for `RV_PLUGIN_LOAD`, an `RvPackNewArgs` for `RV_PACK_NEW`, an `RvPackRenderArgs` for `RV_PACK_RENDER`, an `RvToolCallArgs` for `RV_TOOL_CALL`), and each takes that struct's `ctx` first. A step of a tool call makes one file request through one of the nine file functions in its `RvToolCallArgs`, such as `file_read` or `file_write`, and returns `RV_PENDING`, and the call's next step finds the answer behind `answer` in its own `RvToolCallArgs`. A step that returns `RV_PENDING` without a file or permission request parks its call, and the Host owes it no step until a wake. So such a step first calls `args->waker.wake(args->waker.ctx)` when it wants the next step right away, or a thread of the Plugin makes that call later, when what the tool call waits for is there. `wake` takes the `ctx` of its own `RvWaker` and not the step's, and it is the one function a Plugin may call on any thread, until `RV_PLUGIN_UNLOAD` returns. `caller` (`RV_CALLER_MODEL` or `RV_CALLER_SCRIPT`), `section`, `entry`, and `model` in the same `RvToolCallArgs` tell the step who asked for the call, which section and entry made it, and the JSON text describing the round's model on a model call; `call->resources` carries the JSON text of what the Host offers every Plugin. A Plugin that shapes its tools for a model answers `RV_PACK_RENDER`: its `RvPackRenderArgs` holds the section entry in `entry`, the model as JSON text in `model`, the tools the section offered in `offered` and `offered_len`, and the functions `add_tool` and `refuse`. The Plugin calls `add_tool` once for each tool the model is shown and returns `RV_OK`. A Plugin that does not render answers `RV_ERR_UNSUPPORTED`, and the model is shown the offered tools as they are. `tests/c-layout` compiles the header as C99 and as C++ on every CI run.

For review, call `args->request_permission(args->ctx, json)` when enabled instead of making a file request. For example, send `{"action":"files.search","target":"/src","details":[["Text","TODO"]]}`. After `RV_OK`, return `RV_PENDING` and wait for `permission_answer` on the next step. Proceed only on `RV_PERMISSION_ALLOW_ONCE`. The Host can also supply `emit` for progress. Use the current step's callbacks and `ctx` only during that step, before `finish`.

## Versions

The contract's version is `RV_API_MAJOR`.`RV_API_MINOR`, and `runvil-plugin-sys` has the same version number. While the major version is 0, each version is its own contract, so a Plugin built for 0.16 loads only in a Host that speaks exactly 0.16. From 1.0, minor versions only add, and a Plugin built for 1.n loads in any Host that speaks 1.n or later.

Cargo allows one package per `links` value in a build, and `runvil-plugin-sys` sets `links = "runvil_plugin"`, so a Host can never link two versions of the contract into one binary.

## Platform notes

- Windows: the Harness resolves a library Plugin's own DLL dependencies only from the Plugin's directory and System32. This repository links with the static CRT (`.cargo/config.toml`) so a Plugin does not need the MSVC runtime DLLs; a Plugin built elsewhere should do the same.
- Keep Cargo's default `panic = "unwind"`. With `panic = "abort"`, a panic in a Plugin aborts the Host's process instead of becoming a refusal or a failed call.

## Working on this repository

| Task | Command |
|---|---|
| Regenerate the header after editing `crates/runvil-plugin-sys/src/lib.rs` | `cargo xtask header` |
| Check the header is current | `cargo xtask header --check` (also part of `cargo test`) |
| Sync `tool_info.rs` from sibling `gateway-client` | `cargo xtask sync-tool-info` (`--check` to verify) |
| Test, including the C and C++ layout check | `cargo test --workspace --all-features` |
| Lint | `cargo clippy --workspace --all-targets --all-features` |

The C and C++ layout check needs a C and C++ compiler: MSVC on Windows, and the system compiler elsewhere.

## License

Boost Software License 1.0; see `LICENSE`.
