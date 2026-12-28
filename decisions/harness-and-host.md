# The Harness and the Host API: design decisions

A Plugin set receives one `HostResources` environment at installation (`PluginSetBuilder::with_resources`) and keeps it as the default for attachments. Every trusted Plugin reads the same `RvCall.resources` snapshot across load, attachment, run start, Pack creation, preparation, rendering, and tool invocation. A Host may attach just the selected Plugins; all other native Packs are absent, even from the extra Packs available to Lua. Each attached Plugin starts a separate run for each execution.

An application can share one `PluginSet` across Hosts. Each `Host` has its own Plugin attachments, default prompt finder and resource policy. For each execution the application supplies a `RunSetup` and creates one `Harness`. `Harness::run` steps the Engine, supplies live or recorded answers, records events, effects and answers, and returns a `RunReport`. A `RunControl` sends messages to the run, stops work in flight or cancels the run.

## 1. The layers, `runvil-host`, and `runvil-harness`

### Applications use `runvil-host` directly or pair it with `runvil-harness` for prompts

`runvil-host` aggregates everything an application needs to host models, credentials, virtual file systems, and Rust or C Plugins in its own Rust loop, without pulling in the Engine, the Lua VM, or the prompt Harness. At the crate root it exports `PluginSet`, `PluginSetBuilder`, `AttachedPlugins`, `PluginRun`, `PackCatalog`, `Plugin`, `PluginInfo`, `PluginReport`, `PluginSource`, `HostResources`, and `provide_web_search`. Its modules group `client`, `providers`, `keys`, `mcp_registry`, `plugins`, `plugin`, and `vfs`.

An application calls `PluginSet::builder()...build()` once to load Plugins and freeze Pack registrations, calls `set.attach()`, `set.attach_with(&resources)`, or `set.attach_selected(&plugins, &resources)` to create `AttachedPlugins` per workspace or Host configuration, and calls `attached.begin_run(resources)` to start a `PluginRun`. `run.pack(name).await` opens a Pack on that run, lazily starting at most one C Plugin run per Plugin and awaiting `Pack::ready`. Each application decides whether a `PluginRun` spans one job, one prompt execution, or a multi-turn conversation.

### The Engine emits effects, the Harness answers them, and the Host decides policy

The Engine emits an effect for a model reply, a Pack render, a Pack tool call, a timer or a file operation. The Host sets policy. The Harness owns the effect loop because it sees every request and answer in order, including work that a step withdraws.

The same loop drives recording, replay and live continuation. The journal owns storage and checks history. The Harness decides when an effect can run and when to deliver its answer. The Engine uses the same stepping API in each case.

### A prompt names roles and Pack ids, and the Host binds both

A prompt file names a model by a role, such as `strong`, and a set of tools by a Pack id under `uses:`. The Host binds the roles, its Plugins supply the Packs, and `RunSetup.vfs` is the file system that the run's tool calls work in.

### A Host uses `runvil-harness` to drive a prompt run

`runvil-harness` exports `PluginSet`, `PluginSetBuilder`, `HelpScope`, `help`, `Host`, `HostBuilder`, `Harness`, `RunSetup`, `RunReport`, and `RunControl` at the crate root. `runvil_harness::harness` includes `AttachedPlugins`, `PluginRun`, `PackCatalog`, the live `Plugin`, its `PluginInfo` metadata, `PluginReport`, `HostResources`, and the stock prompt finders. `runvil_harness::plugin` has the Rust Plugin API, including `PackRegistry`, `Pack`, and `PackFactory`. The C contract types are in `runvil-plugin-sys`.

`PluginSet::builder()` accepts a Rust installer with `with_rust_plugin`, a linked C entry point with `with_plugin`, and libraries with `with_plugin_file` or `with_plugin_dir`. To reuse a load in another set, pass `with_loaded_plugin` a handle from `PluginSet::plugins()`, `load_plugin`, or `load_plugin_file`. The new set checks the same Pack descriptors in its own installation order without reopening the library or repeating the load.

For a standalone `PackRegistry`, `insert_plugin_dir` returns a `PluginReport` and leaves the accepted factories holding the loads. Each factory invocation gets its own attachment and Plugin run.

The `runvil-harness` facade keeps the prompt Harness API in one crate and shares the exact same `PluginSet` and `HostResources` types with `runvil-host`. A Host that names shared items such as `Error`, `ToolCallOrigin`, or `ModelId` depends directly on `runvil-types` and imports them from `runvil_types`.

### `runvil-harness` leaves out the Engine's stepping API

`runvil_harness::effect` exposes typed requests and answers for history. Code that steps a run itself imports `Run`, `Step` and `RunParams` from `runvil-engine`, as the Harness does. A Host drives the Harness and cancels through `RunControl`.

### The Host controls saved destinations separately from keys

With `KeyStore`, saving a built-in URL makes the choice explicit even when the URL matches the catalog. This lets the Host distinguish an intended local route from a suggested address. A blank URL or `None` clears that choice for a built-in and leaves a custom endpoint unchanged. Selecting a provider returns a handle that preserves whether it is built in or custom across edits, clearing its key, and deleting a custom endpoint, so legacy name collisions cannot target another account. Writes through clones of one store share a lock; partial failures distinguish a saved definition with a failed key write from an uncertain cleanup outcome that requires reloading.

One application edits settings at a time. When the user supplies a new address and key together, `Provider::set_key_and_base_url` validates both before writing. It removes a previous model or search key before changing its destination so a failed replacement cannot send the previous key to the new server. If that removal succeeds but saving the settings fails, the user must supply both values again. Active runs keep their startup settings.

`KeyStore::reset_settings` discards URL overrides, custom definitions and role assignments even when the settings cannot be decoded. Keys stay in independent accounts. The Host must get approval before sending a retained key to a different destination, including a restored default.

Settings resolution applies one policy across models, search, and downloads, returning each service's validated address, optional credential, and source together while keeping invalid URLs attached to their provider. When the search URL fails validation, resolution still reports whether a search key was present so the Host can reject configured search without sending the key to a fallback or re-reading storage. Per-provider discovery reports ready endpoints, unconfigured providers, and invalid routes so the Host can explain missing choices without probing unconfigured local addresses. An invalid shared OpenAI address is reported for both OpenAI routes while discovery lists OpenAI once. Programmatic role edits take a typed role and support partial updates so omitted roles remain unchanged.

Hugging Face Hub supplies downloadable assets. The Host receives the Hub root and an optional token separately from inference and search. A saved token applies only to the root approved when it was saved. An environment token applies to the default Hub unless the environment names a different root. This keeps a URL edit or settings reset from sending an existing token to another server.

Outbound MCP server definitions follow the same separation between recoverable settings and protected credentials. Each server keeps its enabled state, transport template, and header or environment variable names in the shared settings record, while its values live in an independent account bound to the resolved destination. Changing an environment variable or executable resolution withholds retained values until the user re-enters them for the new destination. Disabled servers are skipped before reading their secret accounts, and the settings store reports its compressed byte count against the native keyring threshold before encrypted vault fallback.

The Host can set startup and call timeouts, simultaneous calls, waiting slots and result size per MCP server. These settings govern execution, so changing them preserves the approved destination. The Host submits and reads them together under `limits`. An edit that omits `limits` keeps the saved choices, so clients that only edit the transport preserve them. An empty object restores the Plugin defaults. The resolved entry passes each override alongside the HTTP or stdio fields to the Plugin.

### A Host can pass a configured client from `runvil-host` directly to the Harness

`runvil_host::client` exports `Broker`, `BrokerConfig`, `BrokerPool`, `Client`, `InferCall`, `InferInput`, `Model`, and `ModelChoice`, while `runvil_host::provide_web_search` registers web search on `HostResources`. For direct inference, configure the endpoints, model, and roles once with `Broker::builder()`. Pass `Arc::new(broker)` to each setup by cloning the `Arc`. A Host can also use `Model` for one model.

The direct broker resolves each selector to an exact endpoint and upstream model. It rejects two deployments with the same model identity because a round could not distinguish them. It lists the configured models locally. The Host requests live discovery separately; discovery either returns a complete, duplicate-free listing or fails with a malformed response. Actual HTTP authentication and authorization refusals from both listing and inference return immediately with the numeric status attached on the error, leaving synthetic in-stream errors unmarked. Search distinguishes valid empty results from malformed containers, validates every request entry point with the same rules, and tags final throttling responses with whether the failure is temporary or an exhausted quota.

`Broker::reconfigured` prepares a replacement for later runs while active runs keep the original credentials and roles. A Host with independent selections can create a `BrokerPool` first. The pool shares HTTP connections by destination and pacing by service, port and credential. Cooldowns and rolling usage windows survive the last client for that credential, so a new run respects the same limits. The application serializes refresh from reading credentials through publishing the replacement so that a delayed read cannot undo a rotation. A failed refresh fails that request.

Import `InferenceBroker`, `ModelSelection` and `OfflineBroker` from `runvil_types`. The shared trait lets the Harness accept either client or a Host's own broker while keeping HTTP and the choice of runtime with the Host.

### The Harness's async code uses `futures-util`, and any executor can poll a run

`harness-runner`, the crate with the effect loop, uses `futures-util` for its async work, and a structural check fails when `runvil-harness` or an internal Harness crate lists `tokio` under `[dependencies]`. A Host therefore awaits `Harness::run` on whichever executor it has.

A Host that uses the HTTP clients in `runvil-host` polls the run on Tokio and passes `Arc::new(tokio::time::sleep)` as its timer.

## 2. `Host`, `RunSetup`, and one Harness per run

### Hosts can share a Plugin set and keep separate attachments

`PluginSetBuilder::build` returns an immutable `Arc<PluginSet>` and separate installation reports. The set keeps every distinct load alive, even between Hosts and even for a Plugin that contributes zero Packs. `Host::builder(prompts).with_plugins(plugins).build()` returns an `Arc<Host>` using that set. Its `plugin_reports()` slice is empty because the application received the reports at installation.

By default `Host::builder(prompts)` builds a private set with the Harness built-ins, `runvil/subagents` and `runvil/user`. Direct installation steps on `HostBuilder` add to that private set, and `Host::plugin_reports()` returns their reports. Switching modes replaces the selection: `with_plugins` discards queued steps, and a subsequent direct installation starts a fresh private set.

Each Host attempts one attachment per distinct loaded Plugin. A refusal makes that Plugin's Packs unavailable on this Host alone. `Host::packs` and `Host::help` still describe the set, so an application can inspect what was installed separately from what this Host can run.

### `Harness::new` takes the `Host`, a parsed `Prompt`, and the `RunSetup`, and `run` consumes the Harness

`Harness::new(host, prompt, setup)` creates the Harness for one run. `Harness::control()` returns a `RunControl`. `Harness::run()` takes the Harness by value and returns a `Send` future, so the Host takes the control first. The Host manages the conversation around a run.

### `Host::parse` parses the prompt before a run exists, and a parse failure returns to the caller unrecorded

`Host::parse(name)` uses the Host's default `PromptFinder`. `Host::parse_with(finder, name)` uses the request's finder for the root and every prompt its `prompts:` lists reach. Concurrent requests can resolve the same names in different directories on one Host. Both methods return finder and syntax errors unchanged. The recorder starts later, inside `Harness::run`.

Both methods check every `uses:` list against the set and this Host's attachments. `RequirementsUnmet` lists missing Packs, entries installed as unavailable and attachment refusals. A linked prompt's name identifies its requirement, as in `- review.md: web is unavailable: runvil/web is not installed`. A failed load leaves its Packs uninstalled; the installation report gives the cause.

### `Host::parse` returns the prompt behind an `Arc`, and every run of the prompt shares it

`Host::parse` returns an `Arc<Prompt>`, and `Harness::new` takes one. A Host that runs a prompt more than once parses it once and passes a clone of that `Arc` to each `Harness::new`. Runs that are in progress at the same time then hold the same parsed prompt, and a later run reuses that parse.

A parsed prompt is shared because a run only reads it. One parse compiles every Lua block and reads every prompt that the `prompts:` lists reach, so a parse or a copy for each run would repeat that work and hold the same prompts in memory again. A Host that wants a changed prompt file to take effect calls `Host::parse` again, and the runs that hold the earlier parse are unaffected.

### A prompt that lists other prompts needs a finder that serves each listed name

A missing link fails the parse at the `prompts:` line that names it. The stock finders can block on file reads, so discovery finishes before the run's future exists.

`runvil_harness::harness` has stock finders. `FindTextPrompt` serves one prompt from text, and `FindFilePrompt` serves one from a file. Each fails a find for any other name with the code `not_found` and the message `no prompt named {name}`, so the two fit a prompt that lists at most itself. `PromptSet` serves the prompts that a Host inserts as text, as files, and as directories, each file of a directory under its file name, such as `greet.md`. A Host whose prompts execute each other therefore gives its `Host` a `PromptSet`, or a finder of its own that serves each name.

`FindTextPrompt::new` and `FindFilePrompt::new` return the finder inside an `Arc`, because that is how a `Host` holds its finder, so a Host passes the result on as it is. Each of them is complete when it is made. A `PromptSet` is filled first, and the Host then puts it into an `Arc` and may keep a second handle for `rescan`.

A run that has started holds its parsed prompt and every prompt that one links, and an `execute` runs one of those. `PromptSet::rescan` lists the set's directories again, which affects what later parses find and leaves every run in progress as it is.

### `RunSetup::new` takes the recorder, the broker, and the timer, and every other field has a default

`RunSetup::new(recorder, broker, timer)` takes `selected_model` and `role_models` from `broker.model_selection()` once. The Host can replace either field for this run without changing what another run inherits. `role_models(...)` replaces the whole map. To change just one role, insert it into the public map.

The other defaults are `None` in `vfs` (so the Harness and journal manage an empty in-memory file system; supplying `Some(handle)` or calling `.vfs(handle)` marks it caller-owned), the empty object `{}` in `args`, the default `RunLimits` in `limits`, 10 in `max_tool_calls_in_flight`, `false` in `has_user`, no callback in `streaming`, no seed in `seed`, so the Harness draws one, and no stops in `stops`. The default limits include 24 loop rounds and 8 concurrent tasks. `resources` defaults to `None`, so the run inherits the Host's resources.

`RunSetup::resources` replaces the entire default set for this run, even when the replacement is empty. Journaling uses `RunSetup::history`. `RunSetup::live_services` sets the `prepare_tool` and `prepare_render` hooks independently of model resolution, so a Host can prepare tools even with a ready broker.

The Harness calls `prepare_render` before each live render with only the Packs offered into that render's Static Set or Dynamic Set. Section entries can offer different Packs, so each render needs its own check. Replay supplies recorded renders directly.

`RunSetup::new` takes `Arc<dyn RunRecorder>`, `Arc<dyn InferenceBroker>` and `Arc<dyn Timer>`. The Host chooses when to create a service and which runs share it. It passes `Arc::new(MemoryRecorder::new())` for a fresh recorder or `recorder.clone()` to keep a handle for reading the records after the run. A concrete `Arc` and an `Arc` of the trait both refer to the original service.

The default of `args` is `{}`, which is what a caller sends when it leaves every argument out. A Host that leaves the field alone therefore starts a valid run of every prompt whose arguments are all optional.

A Host that runs prompts without a model passes `Arc::new(OfflineBroker)`. For a run with history, `RunSetup::restored` takes either a ready broker or deferred services. Deferring requires a prepared startup. The timer remains available because a run can reach live work after replay.

### A journal session uses the ordinary Harness

With a ready broker the Host uses the same calls to start, resume or fork:

```rust
let setup = session.setup(broker.clone(), timer);
let report = Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

The session supplies the recorder, history, arguments, seed and stop notes for this execution. `Harness::run` binds control to the history before recording starts. The application takes `harness.control()` only for its own use. The current broker supplies the model choices for new work, subject to `RunSetup::selected_model` and `RunSetup::role_models`. `Launch.model` is a display label.

When `session.replay_ready()?` is true, the Host can use `session.setup_deferred(services, timer)?` instead. Readiness depends on saved startup settings and prepared Packs. A resume can be ready even if the only action was a stop before the first record. A fresh run, a fork at record zero or a resume interrupted before preparation needs a ready broker for discovery. Missing setup for recorded work or stops, or an incomplete prefix copy, fails replay.

`Journal::open_read_only` lets a caller inspect a recording without executing the prompt or loading Plugins. For execution, the Host supplies the same trusted Plugins. Startup checks the prepared Packs and tool catalog, then the Engine runs the prompt with fresh Lua state. Plugin identities describe the installation. They neither authorize loading a library nor reconstruct a Pack's private state.

`Journal::resume` replays the original program and appends to its unfinished row. `Journal::fork` records a child and leaves the parent intact. For a fork, parse the saved entry and links by finder name or supply a complete replacement graph. The child runs that graph from the beginning and saves it. At the cutoff, the source of answers changes. A Lua edit that leaves the observed prefix unchanged can therefore affect later work. A zero-record fork runs entirely live and can choose new models.

### Each optional field of `RunSetup` has a method that sets it and returns the setup

Each field that `RunSetup::new` starts at a default has a method of the same name, which takes the setup, sets the field, and returns the setup. A Host writes a setup as one expression, as in `RunSetup::new(recorder, broker, timer).args(text).has_user(true)`. The method `selected_model` takes a `ModelId`, and the method `streaming` takes the Host's callback for the live pieces of a reply (see Inference, the clock, and what a Host hands its Plugins). The fields are public too, so a Host that holds a setup assigns a field directly.

The methods let a Host name only the fields it changes. The constructor supplies the recorder, broker source and timer.

### The Host chooses progress and approval independently

`RunSetup::tool_output` receives a live tool call's effect id and plain text. The Host can discard updates, so it can show progress without delaying the run. Only the final result reaches the prompt or model. Replay uses the recorded answer and skips both callbacks. New calls after replay use the current setup.

`RunSetup::tool_approval` receives the effect id, tool id and origin from the Harness and the proposed action from the Pack. The Host checks the action and target against the selected Plugin, project and caller. It escapes untrusted text for display and denies requests it cannot show in full. A separate future answers each question, even on the same call. The Host returns `Deny` if its deadline passes or the reviewer disconnects. Cancellation drops the future, so the Host must discard late replies. By default a run skips interactive review and uses its configured access checks.

### Live tool calls share the file system in `RunSetup`

Live tool file requests use `RunSetup.vfs`. Its `Policy` and the operation sink that `VfsRefBuilder::on_op` installs see those operations. Replayed tool requests use their recorded receipts. Lua `store` operations run on separate private memory stores, including during replay.

The Host chooses where the files of a run's tool calls are stored, because the Engine only executes the prompt, and each file request of a tool call works on the file system that the Engine's caller supplies. A Host's policy ends at that file system, and a store is outside it: a policy decides what a run's tools may do to the Host's files, and the store is the run's own memory. [Files and the VFS](files-and-the-vfs.md) covers the file system.

### The Harness passes `args` to the Engine as the Host set it, and the run's result is the report's `result`

`RunSetup.args` is the text of one JSON object, and the Harness passes it to the Engine unread. The Engine parses and checks the text at the run's first step ([The prompt language](prompt-language.md)), so text that fails the check ends the run with the code `args_invalid`, and the Host reads that error in `RunReport.result`. When the run ends with its final text, `RunReport.result` is that text: the value that the prompt returned, or the text `done` when the prompt returned nil or its walk ran past the last section. A prompt that built a file returns the file's text, and the Harness leaves the run's files unread after the run.

The Harness leaves the check to the Engine so that one piece of code decides what arguments a prompt takes, whichever caller starts the run.

A run has one way in, its arguments, and one way out, its result. The owner's rule: "If a prompt wants to return a file, it should return it as the string of its return value."

### Check recording and history first, then the prompt's result

`let report = harness.run().await?;` propagates `RecorderFailed` if the recorder or history refuses the run, including a replay mismatch. Otherwise the Host receives a `RunReport` with `run_id`, `result` and `unread`.

`let text = report.result?;` extracts the final text or propagates the error that ended the run. Recording starts before live model discovery, so a failed catalog lookup can itself be a recorded result. A replayed model failure reaches the prompt just like a live failure. Cancellation produces `canceled`. A journal breakpoint uses cancellation to stop execution; `Session::breakpoint_hit` identifies the persisted pause.

### The Harness draws each run's seed from the operating system

For a fresh run the Harness draws 32 random bytes, builds a `RunSeed`, and passes it to the recorder in `RunMeta` and to the Engine.

The Engine derives the nonce of the untrusted-output envelope from the seed, and a structural check forbids random sources in every Engine crate, so the Harness makes the draw. A seed read from a clock would be guessable, and a guessable seed makes a guessable nonce. [Tools and Packs](tools-and-packs.md) describes the envelope.

For a resume or fork the journal supplies the saved seed through `RunSetup::seed` and restores the logical start. This keeps the nonce, `math.random` draws and prompt clock reproducible.

### The Harness waits for each Pack's `ready`, and a run that fails its start checks ends at the first step

The Harness begins a Plugin run at the first eligible Pack of each attached Plugin. That Plugin's Packs share the result, including a refusal, for this execution. Concurrent executions of the same `Arc<Prompt>` each get fresh Plugin runs and Pack instances.

Before the first step the Harness awaits every instance's `ready` together, until all resolve or the Host cancels the run. Each Pack bounds its own `ready`, because a timeout in the Harness would be a policy that belongs to each Pack. The Rust default resolves at once. A contract Pack is ready when `RV_PACK_NEW` returns.

The run's first step checks the run's requirements. For a shortfall, such as a Pack whose factory refused this run, it ends the run with a `RequirementsUnmet` error that lists every gap. A cancel raised before or during the `ready` wait ends the run canceled before the Engine starts, dropping the Pack instances without calling `tools` and keeping any queued early messages in `unread`, the same way a cancel during model resolution does. [The Engine](engine.md) lists the checks.

## 3. The effect loop

### Replay checks the prefix before live dispatch

The Harness records the typed request before dispatch and the answer before resuming the Engine. A journal matches the task and its sequence number, request kind and contents, and maps the recorded effect id to the current one. Identical calls can finish out of order. Each receives its own answer at the recorded position, including failures and `Dropped`.

Before a request exists, the Engine can reject a model choice or decide to compact. The journal matches these decisions in each task's order and returns the saved outcomes. For a model request it checks the role when present, its requirements, requested options, messages and tools. A change from `highest` to `high` changes the request even if both select the same level. Deployment labels and locally resolved settings are informational. Tool arguments, including fields named `model` or `provider`, still have to match, as do the reply's ordered output, signatures and stop reason.

Recorded model rounds, Pack renders, tool calls and timers skip their performers. For a tool that requested files, the Harness reports the recorded requests through `Run::request_file` while the tool is pending, answers each child with its recorded receipt, error or drop, then supplies the tool result. Lua store operations run again so later Lua sees their effects.

The first mismatch stops replay. A resume stays open and a started fork fails. Only after the selected records and applicable stops match can the Harness dispatch new work, including a model request left unanswered at the cutoff.

### `Harness::run` is one future that polls every effect

The effect loop polls the future of every effect in flight inside the one future that `Harness::run` returned, on whichever thread polls that future.

The design sets a rule for every performer, which is a broker, a Pack, or a timer: return to the poll quickly, and send blocking work to the Host's own runtime. A performer that blocks stalls every other effect of the run, and the run's stop and cancel with them. The rule covers a performer's own work, such as a network request or a long computation. A file operation is synchronous by design, and the run waits for each one ([Files and the VFS](files-and-the-vfs.md)).

### The Harness answers each `Vfs` effect inline, on the thread that polls the run

A `Vfs` effect is one file operation, and the effect says who asked for it: the prompt's Lua or a tool call ([The Engine](engine.md)). The loop performs the operation itself and resumes the run before it waits again. The operations run one at a time, in the order the Engine issued them, whichever chain or tool call asked for each.

The prompt's Lua asks with a `store` call, and the operation works on a store of the run. A run has the store that it starts with, and one more for each `execute` ([Files and the VFS](files-and-the-vfs.md)). The Harness reaches a run's store only to perform the one operation of a `Vfs` effect. It leaves the store alone before the run and after it.

A tool call asks through the files of its context ([Tools and Packs](tools-and-packs.md)). The loop reads the requests of the calls in flight beside their answers and reports each one to the run with `Run::request_file`. The run issues the request as a `Vfs` effect that names the call, and the loop performs it on the file system of `RunSetup.vfs`, under the call's own identity and the Host's policy. The loop then resumes the run with a receipt of the outcome and hands the whole outcome to the call, which stays in flight throughout. The file operations of a call end when the call lands or is dropped: the loop drops a request that the call still makes, and answers `Dropped`, unperformed, a `Vfs` effect that the run issued for it. A panic of the Host's policy or storage inside an operation reaches the tool as a failed operation, and the run goes on.

With a recorder that answers at once, the loop goes from one file request to the next in one stretch, inside a single poll by the executor that polls the run. So after a bounded number of file requests it returns to that executor once, before it reports the next request. Which task the executor polls next is the executor's choice, so the return is one more chance for the Host's other tasks, one that stops or cancels the run among them, and the executor may still poll the run again first. An executor that takes its tasks in turn runs them then, so a tool call that keeps asking for files shares the thread with them. A file operation is one blocking call, so the loop returns only between operations, however long a backend takes.

The loop performs the operation itself because file operations are synchronous by design, so the outcome is ready when the call returns. The owner's reason: "all file I/O synchronizes the, the harness, and that's in line with our design. Our whole design of Runvil is a single-threaded. It's cooperative asynchrony." A store is memory. The owner's rule: "Every prompt starts with a, a memory store that's completely empty. And that's the only type of store there is. And it doesn't map to any file system path in the virtual file system." Replay rebuilds that store by running the prompt's file operations again.

### The loop catches a performer that panics and answers `Internal` when the effect can fail

The loop catches a panic from a broker, a Pack, or a timer and logs it with the effect id. A panicked model round or tool call is answered with an `Internal` error naming the panic, so Lua sees the `internal` error kind and an uncaught panic ends the run as `Internal`. A panicked render or timer is answered `Dropped`, since those answers have only a success value; a Pack's render that returns an error gets the same answer, logged with its cause.

### The Harness sends each tool call to the Pack named by the id's first segment, and at most 10 run at once by default

The run's Pack instances perform live `ToolCall` and `Render` effects. The Harness finds the Pack from the first segment of the tool id and calls `Pack::call`. The lookup skips the run's tool catalog, because a model can call a model-only tool, which a Pack's `render` adds outside the catalog.

At most `RunSetup.max_tool_calls_in_flight` tool calls run at once, 10 by default, and the loop starts waiting calls lowest effect id first. The count is one for the whole run, so the tool calls of a prompt that an `execute` runs are in it with the calls of the run's own prompt. Chat, render, and timer effects start at once and are outside the count. [Tools and Packs](tools-and-packs.md) covers the cap's reasons and `Pack::call`.

### A tool call of a contract Plugin that waits is parked, and its Plugin wakes it

A tool call of a contract Plugin runs as a series of steps, and the Harness sends a step when the call's future is polled. A step that waits on something of the Plugin's own, such as a reply from the network or a timer, parks the call. The loop polls the call again when the Plugin wakes it, from whichever thread the Plugin wakes on, or when the answer to the call's file or permission request is ready ([Tools and Packs](tools-and-packs.md)). A parked call costs the run no polls. It holds one of the run's tool call slots while it waits, and a stop or a cancel drops it at any time, as it drops any call in flight. A call that its Plugin never wakes therefore holds its slot until a stop or a cancel.

A parked call waits the way every other effect of the run waits, on a wake, so a run whose tools wait on the network or on a timer leaves the Host's threads idle.

### A pending run whose effects are all answered ends with an `Internal` error, unless its main chain waits for a message

A `Step::Pending` with an empty effect list, while every earlier effect is answered, shows that the loop lost an effect. The loop ends the run with an `Internal` error: "the effect loop has nothing to await for a pending run". Because the run never returned `Step::Done`, the report's unread list holds only messages the loop had not yet delivered to the run; messages the run already took into its inbox are omitted. The Engine ends its own stalls with the code `stalled` or `internal`; see [The Engine](engine.md).

When the main chain, the run's root task, waits on its inbox of sent messages, `Step::Pending` sets `waiting_for_input`, and the loop waits for a `RunControl::send` or a cancel. The same applies to a run whose `has_user` is `false`, since a Host may still call `RunControl::send` from code.

## 4. Inference, the clock, and what a Host hands its Plugins

### The Host supplies model inference as an `InferenceBroker`

`InferenceBroker::model_selection()` returns a `ModelSelection` from memory. Its default leaves both fields empty. A broker can select Pro and bind `fast` to Flash even if Flash sorts first in its catalog. The Host sets those choices once, and taking them for a run never reads credentials, contacts a provider or starts a transport.

`InferenceBroker::models()` lists the models the Host offers. `supports_streaming()` says whether the broker can send previews. For each live `Chat` effect, the Harness calls `infer(request, on_event)` on the ready or resolved broker. The request takes its model and settings from the binding. The round identity stays with the Harness so the same broker also works for a standalone caller.

The Host chooses the endpoint, credentials and request limits when configuring the client. Sharing the client keeps its pacing across runs while each run uses its own callback and `RunControl`. [Model calls and conversations](models-and-conversations.md) covers the request a round sends.

### Fresh runs discover models before startup, and replay exposes the current local catalog

For ordinary startup the Harness awaits `models()` until the broker answers or the Host cancels. It resolves `RunSetup.role_models` by exact `ModelId`. If the map omits `default`, the Harness uses `RunSetup.selected_model`, or the first listed model when the Host left the selection open. An ID that fails lookup ends the run with `RequirementsUnmet` and reason `model_absent`. The Engine receives both the role map and `ModelCatalog`.

With prepared history the Harness supplies Lua with current information from `InferenceBroker::local_catalog()` and the setup's selections, or `LiveServices::local_models()` for deferred services. Both hooks read from memory and default to an empty catalog. A role can still replay without a deployment. A prompt that explicitly checks `models.available()` sees today's list, so an assertion about yesterday's list can fail.

### The first live render or model round resolves the current broker

After the prefix and its stops match, the Harness uses the ready broker or awaits `LiveServices::resolve_broker()` for the current `Arc<dyn InferenceBroker>`. Live renders and rounds share the lookup and the broker's `models()` result. Recorded and stopped rounds skip both lookup and inference, so a fully recorded run can replay offline.

Each live request binds just the role it needs. If `fast` now selects a different model, that model answers the next `fast` request, including one left unanswered at the cutoff. A catalog handle keeps the exact ID Lua selected from today's list. The Harness checks the role's requirements and requested options against the current deployment. A loop request must fit its current input allowance as issued. A new request can send earlier conversation content to the current provider. The direct client rejects incompatible private or signed history before sending.

Lookup and inference belong to the same cancelable round. The Harness checks cancellation again when lookup returns. Even if the resolver cancels and returns a broker in the same poll, the Harness answers `Dropped` and skips inference. Otherwise a failed lookup answers the round with the error.

### `OfflineBroker` is the stock broker of a Host that runs prompts without a model

`runvil_types::OfflineBroker` returns an empty catalog from `models()` and fails every `infer` call with the code `Unavailable`. On a fresh run the Harness passes the Engine an empty role map by default. A prompt that asks no model runs to its end. A `models.infer` or a `models.loop` raises an error of kind `model_required` before a round reaches the broker ([Model calls and conversations](models-and-conversations.md)). An explicit model ID fails fresh discovery with `RequirementsUnmet`. On replay the Harness can supply every recorded answer offline. Only new work that needs a deployment requires one.

The Harness exports the broker because Hosts run prompts without a model: a tool that runs a prompt whose Lua does all the work, and a Host waiting for the user to configure a provider. Each would otherwise write the same broker and import the chat vocabulary of a round to do it. The Host still passes the broker to `RunSetup::new`, so a run without a model is a choice that the Host's code states.

### A Host streams through a callback on its setup, and each Host owns its queue

A Host that shows a reply as it forms sets `RunSetup::streaming` to a callback. The Harness forwards text and reasoning deltas from a section's own live loop rounds as `(InferenceRound, StreamDelta)` in order. Argument fragments and interim usage stay out of this display. A nested `models.infer` supplies only its finished reply. Callbacks end when the future ends or is dropped. The journal records the final answer, so replay uses the same output even when the Host ignored all previews.

The callback is the simpler primitive, and each Host owns its queue. The Host chooses the queue's type, its capacity, what happens when it is full, and how much memory it may use, where a stream from the Harness would choose one answer for every Host. A Host that lags stops taking pieces in its own code, keeps the first part of the reply, and takes the rest from the finished reply.

The callback returns at once and never calls into the Harness. It runs inside the future that drives the run, so a callback that waits stalls every effect of the run. The Harness is not reentrant, so it promises nothing about a call to `RunControl::send`, `RunControl::stop_round`, or `RunControl::cancel` from the callback. A Host that reacts to a piece does so from its own code, outside the callback: the callback hands the piece to a channel, a flag, or a broadcast and returns, and the Host's own task then stops the round or cancels the run. A callback that panics ends its round as a broker that panics does: the Harness answers the round with an `Internal` error naming the panic.

### The Host's `Timer` performs each sleep and stamps each run's start

`Timer` is a trait with the methods `sleep(duration)` and `now()`. `sleep` returns the future that the loop polls for a live `Timer` effect. `now` supplies the start time when history does not provide one. Its default reads the system clock.

The timer is a required argument of `RunSetup::new`, so a Host that leaves it out fails to compile. A timer that a Host could leave out would be missed only at a timed wait inside a run. It is part of the setup because a run is what uses it: the Harness reads the run's start from it and performs the run's sleeps through it, and a parse never waits. A Host that only parses prompts therefore supplies no timer, and two runs of one Host may each have a clock of their own.

### `Timer` accepts any sleep function, such as `tokio::time::sleep`

`Timer` is implemented for any thread-safe function `Fn(Duration) -> Fut` returning a `'static` `Send` future, using the default system-clock `now`. A Host on Tokio passes `Arc::new(tokio::time::sleep)` directly to `RunSetup::new`, while `runvil-harness` itself stays free of Tokio. A Host on another runtime passes that runtime's sleep function or implements `Timer` when it also needs a custom clock.

### The Host hands a Rust Plugin what its Packs need as the arguments of `install`

A Rust Plugin's `install` takes a `PackRegistry` and whatever its Packs need as plain arguments, as in `with_rust_plugin(move |packs| plugin_mcp::install(packs, servers, runtime))`. The set's builder calls the installer once. Its factories share those arguments across the Hosts using the set.

A plain argument is enough because a Rust Plugin is compiled into the Host and shares the Host's Rust types, and the compiler checks that the Host passes each argument. [Tools and Packs](tools-and-packs.md) covers a Pack's side.

### The Host authorizes resources for each execution

`HostBuilder::with_resources` sets the Host's defaults for contract Plugins (and for Plugins loaded directly in a private set). Without it, a Host inherits the shared `PluginSet`'s installation resources; passing an empty `HostResources` explicitly replaces them. `HostResources::provide(name, read)` registers a reader for a JSON value under a vendor and name, such as `runvil/web-search`. An invalid or duplicate name returns `InvalidValue`.

The loader calls each `read` once per live operation (load, attachment, run start, Pack creation, native prelude open, render, and tool call) and lends the resulting JSON object text through `RvCall.resources`. Pack creation's snapshot is reused across preparation polls, and a tool call's first-step snapshot is reused across later steps. Restore, replay, help, and teardown receive `{}` without consulting readers. A `read` that returns nothing leaves its resource out of that snapshot, and a `read` that panics fails that operation before invoking the Plugin so cleanup still runs. A clone of a `HostResources` shares the functions, and its `Debug` lists the names and leaves the values out, because a value can hold a key.

A resource is read when a call starts so that a Host whose value changes has nothing more to do: the next call reads the new value, and no task of the Host hands changes on. `provide` takes a function alone, because a value that stays the same is a function that returns it. A resource is a JSON value because that is what crosses the contract: a Plugin in any language reads the text, where a Rust object would stay on the Host's side. [Tools and Packs](tools-and-packs.md) covers a Plugin's side.

### Each installation step returns a report independent of the load

`PluginSetBuilder::build` runs steps in order. The first accepted registration keeps its Pack id, including an entry installed as unavailable. A refusal leaves accepted Packs in place and later steps still run. The application decides whether to use the resulting set.

Each `PluginReport` owns the name, version and source of each successful contract Plugin and the step's errors. A rejected Pack appears as a failure alongside its Plugin's metadata. A Rust installer reports any error it returned. Discarding reports immediately or keeping them past teardown leaves the lifetime of every Plugin unchanged.

Relative paths resolve at build time. A directory step tries libraries in file-name order, accepts the first successful load of each Plugin name and reports individual failures while continuing with the rest. An unreadable directory produces one `PluginLoadFailed` with reason `directory`. Separate steps may load the same Plugin name.

`PluginReport::failures` follows file order so each library's diagnostics stay together. The Harness loads the directory before registration, but lists each Plugin's Pack refusals in declaration order at that library's position, before any failure from the next file.

`build()` runs foreign code. Opening a library runs its initialization code, and Rust cannot check that an entry point follows the C contract. A Host therefore names only libraries and entry points that it trusts.

### A Host offers Brave Search to trusted Plugins

`runvil_host::provide_web_search(resources, current)` registers `runvil/web-search` once per `HostResources`. The loader calls `current` as each tool call starts. It returns a `WebSearchResource` or `None` to omit the entry for that call. The [web Pack](tools-and-packs.md) makes its own HTTP request, so every Plugin receiving the entry can read the Brave key.

When the Host supplies a nonempty startup settings object, the web Plugin uses that choice until unload, including a decision to omit search. Only an empty startup object lets the Host choose search settings per call. `WebSearchClient::try_new()` reports an initialization failure immediately so a retry keeps the system proxy policy.

`provide_web_search` also accepts direct Brave Search. The entry supplies a key and can override the Brave API root. When reading either route, `WebSearchResource` validates the supplied destination before a request can use the key. A missing entry returns `Transport`. An invalid entry returns `ToolOther` so a configuration error stays distinct from temporary unavailability.

## 5. The recorder and run events

### The Host supplies the `RunRecorder` and receives a run's events through it

`RunRecorder` is a trait with the methods `begin_run(meta)`, `append(run, record)`, `append_event(run, record, event)`, `record_stop(run, stop)`, and `end_run(run, result)`.
`begin_run` returns a `RunId`, `append` adds the record of one effect or one answer, `append_event` adds the record of one event, `record_stop` notes a stop the loop acts on, and `end_run` closes the run.
The Host chooses the storage: `MemoryRecorder` stores runs in memory, and `runvil-journal` persists them in SQLite.
Calls for different runs may overlap, so each recorder locks its own state.

History checks startup before `begin_run`. A refusal there skips the recorder. The Harness stops calling the recorder if history or the recorder refuses the run or the saved stops differ. It returns `RecorderFailed` with the run id if the recorder issued one. Only a run that reaches completion calls `end_run`.

A Host sees a run's events through its recorder: `append_event` is the one call in which the Harness passes an event to the Host. The call hands over the event's record and the event itself. Its default stores the record through `append`, so a recorder that only stores a run implements `append` and leaves `append_event` as it is. A recorder that wraps another recorder passes the call on to the `append_event` of that recorder.

The record is JSON because a store keeps it as text. The event itself is for a Host that shows a run's progress, or that stores a part of an event in a place of its own: such a Host reads the value, where it would otherwise parse the JSON of the record back. Both arrive in one call, so the recorder decides in which order it stores and shows an event, and it refuses an event as it refuses any write.

### The Harness writes every event, effect, and answer in loop order

The loop writes a step's events before it starts the step's effects, each effect before its performer starts, and each answer before the run resumes with it. A finished Engine run answers each effect once, including a `Dropped` answer for an effect issued and withdrawn in one step. An interruption can leave requests unanswered. A recorder that returns an error stops its run.

The journal saves the binding, options and actual tool definitions alongside each `Chat` request's message delta. A successful model answer keeps the ordered output the prompt received. Inspection and replay derive the compact answer from that output and check it against the original summary's checksum. This keeps one copy of the reply text in the answer even if the Host displayed a preview twice. A tool file answer keeps the observed result alongside the Engine's receipt, which may be only a byte count. The enclosing `ToolCall` has its own answer ([The Engine](engine.md)).

For a dispatched model call, the answer's `attribution` gives the configured `provider` (or server ID), `requested_model`, optional `reported_model` and status `answered`, `failed` or `dropped`. A request alone identifies neither a dispatch nor a reply. A fork preserves the attribution of copied answers. If it copies only the request, the new answer identifies the actual attempt, which can use a different provider.

The loop records a withdrawn effect because each `Chat` record names an earlier round by id, in its `after` field. With every effect recorded, the `Chat` records of one message list, in record order, are exactly its sends, and every `after` names a recorded round.

### Events are values that `Run::step` returns, and dropping them leaves the run unchanged

An `Event` is one thing that happened in a run, such as a section start, a model reply, or a tool result. `Run::step` returns the events beside the effects, and each has a `section` and a `provenance`, the task id with a sequence number. The Engine's docs state the contract: dropping every event "leaves a run's outputs, errors, and ordering" unchanged.

Events exist to show a run's progress: a run that reported only its result would be one silent call that lasts minutes. [The Engine](engine.md) lists the event kinds.

### A reply from `models.infer` is an `assistant_reply` event with `origin` set to `infer`

The `origin` of an `assistant_reply` event is `chat` for a loop turn and `infer` for a `models.infer` call. A mixed turn can report thinking, an `assistant_reply` and `assistant_tool_calls` under the same round id. The reply reports final usage once. A client-call-only turn without metrics can report just the calls.

A second event kind for `models.infer` replies would duplicate the reply payload, and every Host would have to learn it.

### `RunMeta` identifies the logical start

`begin_run` receives `seed` and `started_at` and returns a `RunId` for later records. Each journaled fork has its own wall times and the parent's logical start. The journal saves the actual parsed sources when the row opens and marks setup ready after Pack preparation, before the first Engine step. Replay restores limits and user access. The current setup determines model selection, role assignments and the catalog.

### Recorded JSON reads back as the identical value

Every payload that the Harness passes to a recorder is JSON that parses back to the same value and prints as the same text. Object keys are sorted, numbers are finite, and the workspace enables the `float_roundtrip` feature of `serde_json`. `AGENTS.md` states the rule.

Replay compares the new run's observable history with the saved payloads. With the feature off, the float `3.9078000000000004` reads back as `3.9078`.

### The journal commits the result before checkpointing

The terminal transaction saves status, result or reason and output files together. A pause uses the clean cutoff. File journals then attempt a truncating WAL checkpoint while the writer still owns the journal. A reader can keep the log busy past the bounded wait. The Host can retry `Journal::checkpoint` after that reader finishes, without rerunning the prompt. A main-file copy requires a successful checkpoint and idle writers through the copy.

Read-only inspection leaves older schemas in place. Execution requires the saved setup and typed details for the chosen prefix, because consulting current services to fill a gap could repeat an action.

## 6. The run inbox, stop, and cancel

### `RunControl` has the calls `send`, `stop_round`, and `cancel`

`RunControl` is a handle that the Host clones and calls from any thread. `send(text)` queues a message for the run's main chain. `stop_round()` drops the work in flight, and the run continues. `cancel()` ends the run.

A stop is a call of its own because a cancel ends the run. Stopping the round lets the Host continue the conversation on the same run. The handle omits an unsend, since a message that `send` accepted is committed.

### `RunControl::send` queues text for the main chain, and `RunReport::unread` returns what the run left unread

`send` queues the text and returns `true`.
The next time the loop waits, it delivers each queued message to the Engine, records the events of the delivery, and steps the run.
If the run exhausts its replay positions, the Engine returns any unaccepted text unread. The Harness records the failure without inventing a delivery event.
When a stop is raised as the loop takes the messages, the loop acts on the stop first and delivers them at a later wait, the next one unless another stop comes first.
Once the run has ended, `send` drops the text and returns `false`.
`RunReport::unread` lists the messages still in the inbox at the end and the ones that the loop left undelivered, so that a Host can return them to the person who sent them.

`send` applies only to the main chain: a sub-agent is a task in the same run, and only a run has a `RunControl`. [Tasks and fanout](tasks-and-fanout.md) covers what the main chain does with a message.

### The events `inbox_message` and `inbox_waiting` tell the Host whether the main chain waits for input

The Engine emits `inbox_message` when a message enters an inbox and `inbox_waiting` when a chain starts to wait on an empty inbox. Both name the chain in their `provenance`, and the main chain is task `0`. A Host reads them as its recorder receives them: after `inbox_waiting` on task `0` the run waits for the person, and after the next `inbox_message` it continues.

### `RunSetup.has_user` says whether a person answers the main chain

A Host sets `has_user` to `true` when a person can answer the run's main chain, and the run then has the built-in `runvil/user` Pack. With `false`, the Harness marks that Pack unavailable with the reason "this run has no user", and the first step refuses a prompt that declares `uses: [user]`. [Tools and Packs](tools-and-packs.md) covers the `user` Pack.

### A stop drops the effects in flight, and the run continues

`stop_round` raises a flag. When the loop sees it, the loop lowers the flag, aborts every effect in flight and every tool call waiting for a slot, and answers each `Dropped`. A tool call whose `ToolDescriptor` sets `survives_stop` continues. The cancel flag is still clear, so each Lua call that waited raises the canceled error, and a `pcall` around it lets the prompt continue.

The loop lowers the flag even when the set of effects in flight is empty, so a stop leaves every later effect untouched. A stop drops tool calls as well as model rounds, because a tool call in flight inside `models.loop` would otherwise continue, and the agent would still be busy after the stop.

### A stop raised before a send takes effect first

For a Host that calls `stop_round` and then `send`, the stop applies first: the loop drops the round in flight, `models.loop` raises the canceled error, and the message waits in the inbox for the chain's next read.
The loop checks for a stop as it takes a message and before the step that applies it, so a stop drops the round before the step applies the message.
The Engine withdraws a model round that is in flight when a message is delivered, and issues it again with the message.
A stop that the loop first sees after that step drops the reissued round unstarted, because the reissued round is the request that the Host stopped.

A message leaves tool calls running. To cut a long tool call short, the Host stops the round and then sends.

### The recorder notes each stop, and a resumed run acts on it at the same point

`RunRecorder::record_stop` receives the record count, the position and kind of the stop check, and how many effects the stop reached. The loop waits for the note before dropping work. A stop during a file operation takes effect after that operation and its answer. The note matters even when the stop reached nothing, because an answer delivered too soon can change which work a later stop reaches.

`Session::setup` restores these notes through `RunSetup::stops`. History replays inbox messages in order and holds later answers until the appropriate stop. `session.replayed().await` returns `true` once all recorded entries and stops match and `false` on divergence. An empty prefix with no stops settles even before startup. A fully recorded run can settle without reaching live work. A different check or count can fail replay with `RecorderFailed` and reason `stops_differ`.

### A journal breakpoint ends the run at a safe prefix

Breakpoints match live records only. A match inside a tool call, a file operation or a stop and its drops waits for a safe boundary across all tasks. `pause_seq` counts the records to keep, excluding subsequent cancellation cleanup. An explicit fork through unsettled work or into that cleanup fails with nearby safe positions. Inspection and file export can still use those record positions. This boundary protects the ordering of recorded operations; it cannot undo changes to external files or services.

### A cancel drops every effect and ends the run with the `canceled` error

`cancel` sets the run's `CancelHandle`. The loop answers every effect `Dropped`, including calls that survive stops and calls that wait for a slot, and steps the run to `Step::Done`. The Engine reads the same flag, and its `pcall` raises a caught error again while the flag is set, because a cancel is the only way to stop a runaway loop.

`CancelHandle::child()` returns a handle that its parent also cancels. A caller of the Engine can give each of several runs a child of one parent, so that one cancel of the parent ends them all. The Harness creates one handle for each run. Every task of a run shares the run's handle, so the handle cancels the run as a whole, and the owner of a single task stops it with `tasks.cancel`.

Each waiter on `CancelHandle::canceled()` registers separately on the handle and each ancestor before checking the flag. Canceling both a child and its parent can wake the same waiter twice before its next poll. The flag stays set.

### `runvil_harness::help` works before a Host attaches, and `PluginSet` serves direct metadata queries

`PluginSet` provides model-independent `pack_catalog`, `pack_help`, and `tool_help` queries without Engine dependencies. For prompt applications, `runvil_harness::help(&set, scopes)` renders Markdown for `HelpScope::Index`, `All`, `Engine`, or `Topic` before attachment, combining the Engine reference and built-in Packs with the installed set. An empty request returns the index. `Host::help` renders the same Markdown over the Host's selected view. Help works even if execution would be refused because it skips attachment, run setup, Pack creation, model selection, and rendering. [Tools and Packs](tools-and-packs.md) describes the metadata queries.

When the Harness nests documentation under a help topic, it shifts the headings down to fit, up to level six. It writes underlined headings with leading hashes and escapes a literal trailing hash when Markdown would read it as the end of the heading. This keeps the hash in the displayed title.

## 7. Planned work

Each of these items is still to be built.

- **Small records for large answers.** Today an answer record stores the whole tool output, or the whole file text for a `store` call, so the record contains a copy of everything a script reads. For a file operation of a tool call the answer record holds a receipt, such as the number of bytes of a read.
- **A step hook.** Pack code that rewrites an effect or its answer between `Run::step` and the performers. Today the loop starts each effect as `Run::step` returned it and resumes the run with each answer as its performer returned it.
- **More for a Host to hand its Packs.** Secrets, a schedule, a model client for Packs, and the parent environment of a sub-run. Today a library Plugin is lent the Host's resources, such as Brave Search, which a shipped Pack reads.
- **One Plugin API.** `mcp` as a Plugin that follows the C contract, which a Host names with `with_plugin`, and with it contract functions for configuration, an unavailable Pack with its reason, and the origin of a call, and something in place of the runtime handle that the Host passes to `install`. Today the Plugin is a Rust function named `install`, compiled into the Host, which takes its list of servers and the Host's runtime handle as arguments ([Tools and Packs](tools-and-packs.md)).
- **Approvals.** An approval as an effect of its own, with the dialog in the Host. Today the effect kinds are `Chat`, `Render`, `ToolCall`, `Vfs`, and `Timer`. When the `Policy` of `RunSetup.vfs` returns `Ask` for a file operation of a tool call, the file system refuses it with `VfsError::ApprovalRequired`, and a store operation passes the `Policy` by.
- **Requirement gaps before a run.** A call that returns every gap as data before a run exists. Parsing checks installation and attachment; execution checks the requirements that depend on the run.
