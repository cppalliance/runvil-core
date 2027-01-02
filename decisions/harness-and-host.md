# Harness and Host: design decisions

## Policy and execution

### The Engine emits effects, the Harness answers them, and the Host decides policy

The Engine emits an effect for a model reply, a Pack render, a Pack tool call, a timer or a file operation. The Host sets policy. The Harness owns the effect loop because it sees every request and answer in order, including work that a step withdraws.

The same loop drives recording, replay and live continuation. The journal backend stores opaque entries. The Harness adapter checks typed history. The Harness decides when an effect can run and when to deliver its answer. The Engine uses the same stepping API in each case.

### A prompt names roles and Pack ids, and the Host binds both

A prompt file names a model by a role, such as `strong`, and a set of tools by a Pack id under `uses:`. The Host binds the roles and its Plugins supply the Packs. By default, tool files live in private memory and replay reconstructs successful changes there. `RunSetup::vfs` supplies caller-managed files, even for a new memory volume. Replay leaves them untouched so retaining a handle or inspecting files cannot change recovery.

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

### The Host chooses where to poll a run

The Harness and its journal adapter work independently of the async runtime. Recording, replay comparisons and file operations run synchronously on the thread polling `Harness::run`. A durable commit can block that thread. The Host chooses where to drive the whole run and where to perform inspection.

A Host using the HTTP clients in `runvil-host` can poll the run on Tokio and pass `Arc::new(tokio::time::sleep)` as its timer. Agent drives the run on a worker thread so the runtime can still service I/O, timeouts and cancellation during a commit. The worker retains the journal guard until the run stops, even if its caller leaves.

## Share setup, isolate executions

### Hosts can share a Plugin set and keep separate attachments

`Host::builder(finder)` creates a private set with `with_plugin`, `with_plugin_file` or `with_plugin_dir`. The Host owns the attachments and exposes installation reports through `Host::plugin_reports`. Both builder modes include the Harness built-ins `runvil/subagents` and `runvil/user`.

`PluginSetBuilder::build` returns an immutable `Arc<PluginSet>` and separate reports. Each distinct load stays alive, even between Hosts or with zero Packs. `Host::from_plugins(set)` returns a `SharedHostBuilder`. Use `with_prompts(finder)` for a default finder or `parse_with` per request. Separate builders prevent a shared set from silently replacing queued installations.

Ordinary `build()` attempts one attachment per distinct loaded Plugin. A refusal makes that Plugin's Packs unavailable on this Host alone. `Host::packs` and `Host::help` still describe the set, so an application can inspect what was installed separately from what this Host can run.

`build_selected(&names)` on the shared builder attaches exactly the named Plugins. An empty selection keeps only built-ins. Unknown or ambiguous names fail, and attachment refusal rolls back the selection so a restricted workspace cannot silently run with a partial set. Reattaching the selected set preserves that restriction.

Standalone applications use `runvil_host::plugins::load_plugin_file` or `load_plugin_file_with(path, &resources)` and `PluginSetBuilder::with_loaded_plugin` for existing handles. Reusing a load preserves its original environment. A prompt Host manages its own attachments.

Construction, finder reads and final release can block. A Plugin stops its workers before unload returns. Core orders Pack deletion, run end, detach and unload by ownership. A single `Arc` release may leave other owners, so the application chooses where to wait and for how long.

Parsing precedes recording because a malformed prompt never starts a run.

A parsed prompt is shared because a run only reads it. One parse compiles every Lua block and reads every prompt that the `prompts:` lists reach, so a parse or a copy for each run would repeat that work and hold the same prompts in memory again. A Host that wants a changed prompt file to take effect calls `Host::parse` again, and the runs that hold the earlier parse are unaffected.

`Host::check_prompt` checks versions before Pack declarations on an existing graph. This lets argument validation and execution use the same sources even when a finder changes between reads. `Host::parse` and `Host::parse_with` apply the same checks. A declaration failure reports `packs_unavailable` so applications can offer installation guidance without guessing from unrelated requirements. A run that only lacks an interactive user reports `user_required` instead.

The Host supplies linked prompts rather than making the parser depend on a filesystem. Supplying the recorder, broker and clock explicitly makes offline execution a deliberate choice. The Engine checks arguments so every caller gets the same validation.

### A journal session uses the ordinary Harness

`runvil-harness-journal` supplies the recorder and history to the ordinary effect loop. It uses `ForkJournal` from `runvil-journal` for execution and accepts an `ArchiveReader` for trusted inspection. The adapter converts run IDs and storage errors at that boundary. The Harness runtime knows only its own recording interfaces. See [journal recovery](journal.md).

`RunSetup::new(recorder, broker, timer)` starts a ready run. A session pairs its own recorder and history through `session.setup(broker, timer)` and supplies arguments, seed and stop notes. Custom integrations pass `Recording::paired(recorder, history)` to `RunSetup::restored(recording, source, timer)`. `Harness::run` binds control to the history before recording starts. The application takes `harness.control()` only for its own use. The current broker supplies the model choices for new work, subject to `RunSetup::selected_model` and `RunSetup::role_models`. `Launch.model` is a display label.

Use `session.setup_offline(reason, timer)` for offline execution or full playback without credentials. Agent resolves credentials eagerly for live work. A setup failure stops fresh live startup. For a continuation, Agent passes the error to offline setup so prefix breakpoints and tool-only work can still succeed. Tool permissions and search resources remain independent of model routing.

`Journal::open_read_only` lets a caller inspect a recording without executing the prompt or loading Plugins. For execution, the Host supplies the same trusted Plugins. Startup checks the prepared Packs and tool catalog, then the Engine runs the prompt with fresh Lua state. Plugin identities describe the installation. They neither authorize loading a library nor reconstruct a Pack's private state.

Continue an interrupted prompt with `Journal::fork`. This records a child and leaves the parent intact. Use `Journal::prepare_fork` when the Host needs to read the selected sources or metadata before constructing the session. Parse the saved entry and links by finder name or supply a complete replacement graph. The child runs that graph from the beginning and saves it. A Lua edit that leaves the observed prefix unchanged can affect later work. An explicit `Record(0)` fork runs entirely live and can choose new models.

Each fork shares immutable records and stops before its cutoff and appends only new ones. The journal reads the selected ancestor ranges oldest first, preserving absolute positions. A model request or timer still pending at a safe cutoff can run live, even if the parent recorded its answer later.

### The Host chooses progress and approval independently

`RunSetup::tool_output` receives a live tool call's effect id and plain text. The Host can discard updates, so it can show progress without delaying the run. Only the final result reaches the prompt or model. Replay uses the recorded answer and skips both callbacks. New calls after replay use the current setup.

`RunSetup::tool_approval` receives the effect id, tool id and origin from the Harness and the proposed action from the Pack. The Host checks the action and target against the selected Plugin, project and caller. It escapes untrusted text for display and denies requests it cannot show in full. A separate future answers each question, even on the same call. The Host returns `Deny` if its deadline passes or the reviewer disconnects. Cancellation drops the future, so the Host must discard late replies. By default a run skips interactive review and uses its configured access checks.

The Host chooses where the files of a run's tool calls are stored, because the Engine only executes the prompt, and each file request of a tool call works on the file system that the Engine's caller supplies. A Host's policy ends at that file system, and a store is outside it: a policy decides what a run's tools may do to the Host's files, and the store is the run's own memory. [Files and the VFS](files-and-the-vfs.md) covers the file system.

### Check recording and history first, then the prompt's result

`let report = harness.run().await?;` checks the version of a raw graph before starting history, opening a recording or consulting services. A version error returns directly so an invalid graph cannot interrupt an existing recording. The call propagates `RecorderFailed` if the recorder or history refuses the run, including a replay mismatch. Otherwise the Host receives a `RunReport` with `run_id`, `result` and `unread`.

`let text = report.result?;` extracts the final text or propagates the error that ended the run. A replayed model failure reaches the prompt just like a live failure. Cancellation produces `canceled`. A journal breakpoint uses cancellation to stop execution; `Session::breakpoint_hit` identifies the persisted pause.

### The Harness draws each run's seed from the operating system

For a fresh run the Harness draws 32 random bytes, builds a `RunSeed`, and passes it to the recorder in `RunMeta` and to the Engine.

A seed lets the Engine derive repeatable values without consulting an operating-system entropy source.

For a fork the journal supplies the saved seed through `RunSetup::seed` and restores the logical start. This keeps the nonce, `math.random` draws and prompt clock reproducible.

### Readiness belongs to the Pack

The Harness waits for readiness before stepping. Only the Pack knows how long its external dependencies can reasonably take and must bound that wait. A failed start still goes through the first step so the failure is recorded like any other run outcome.

## One loop for replay and live work

### Replay checks the prefix before live dispatch

The Harness records the typed request before dispatch and the answer before resuming the Engine. The journal checks the task, sequence number, request kind and contents. The Engine assigns effect IDs in issue order, so requests and answers must match the recorded IDs even when identical calls finish out of order. A live answer can then refer directly to a request in the parent.

Catalog reads are local, so unused reads leave replay unchanged. For a model request the journal checks the requested role or exact server and model ID, its requirements, requested options, messages and tools. A change from `highest` to `high` changes the request even if both select the same level. Deployment labels and locally resolved settings are informational. Tool arguments, including fields named `model` or `provider`, still have to match, as do the reply's ordered output, signatures and stop reason.

During replay the Harness holds outstanding requests as data, keyed by effect ID. It checks recorded answers and nested file requests at their absolute positions. Recorded inbox batches enter at their release points. New Host messages wait for live execution. Cancellation can interrupt replay. If the next action cannot occur, the driver reports the mismatch at that position.

For a tool that requested files, the Harness reports each operation through `Run::request_file` while the tool is pending, answers each child with its recorded receipt, error or drop, then supplies the tool result. An opted-in Pack receives the accepted historical outcome once before the Engine resumes. Lua store operations run again so later Lua sees their effects.

One `Run::step` can produce records on both sides of the cutoff. Suppose it issues A at 29 and B at 30. A fork at `Record(30)` matches A, publishes the prefix and records B from the same step. If A still needs an answer, the Harness keeps it under its original ID. Repeating the step or recording A again would change the history.

The adapter publishes the inherited range once all selected records and controls match, including any cancellation and its wake. The child records the same cancellation evidence so another fork can verify it again. A mismatch or publication failure prevents live dispatch. If verification fails, inspect or abandon the child and retry from the parent.

### Replay distinguishes what woke the Harness from when it noticed cancellation

Two different actions can wake the Harness and reach the same `BeforeStep` cancellation checkpoint. The journal saves the accepted action with the cancellation because record order alone cannot distinguish them.

- The Engine can accept a tool's read before cancellation but emit the request after teardown events. Replay checks the pending tool's effect ID, passes the next recorded file request to `Run::request_file` and checks the returned child ID. The Harness matches the events, request and drops for the read and its parent in order without reading the file.
- The Harness can take a Host message batch and accept ready answers before noticing cancellation. Replay restores the pending texts once at the original wait's record and check counts, then accepts only the intervening answers. The batch stays unread. The final unread list mixes sources and cannot identify the batch or its release point.

### `Harness::run` is one future that polls every effect

The Harness uses [Runvil Scheduler](../crates/runvil-scheduler/README.md) to poll live futures by effect ID inside the run's own task. Tool calls share a cap and wait in issue order. Other jobs bypass the cap. Submission registers a job. Polling starts it. The Engine separately decides which prompt chains can run.

The Harness selects withdrawals using provenance and stop policy. The scheduler removes the whole group before refilling slots, so a queued call selected for withdrawal stays unpolled. The Harness records each drop and translates performer panics into answers. Canceling a future ends local waiting, but a remote service may already have acted.

The design sets a rule for every performer, which is a broker, a Pack, or a timer: return to the poll quickly, and send blocking work to the Host's own runtime. A performer that blocks stalls every other effect of the run, and the run's stop and cancel with them. The rule covers a performer's own work, such as a network request or a long computation. A file operation is synchronous by design, and the run waits for each one ([Files and the VFS](files-and-the-vfs.md)).

The loop answers file operations inline because storage is synchronous. Replay repeats prompt store operations to rebuild memory; replaying answers alone would leave later reads with an empty store.

### The loop catches a performer that panics and answers `Internal` when the effect can fail

The loop catches a panic from a broker, a Pack, or a timer and logs it with the effect id. A panicked model round or tool call is answered with an `Internal` error with a fixed message that excludes the panic payload, so Lua sees the `internal` error kind and an uncaught panic ends the run as `Internal`. A panicked Pack render or timer is answered `Dropped`; a Pack's render that returns an error gets the same answer, logged with its cause.

The Engine resolves the live render target before Pack preparation. The Harness checks cancellation and asks the Host whether the offered Packs can continue. A binding failure, a Host refusal or a guard panic (reported as `Internal`) ends the run with a recorded `RenderFailed` answer. This prevents Lua from continuing with missing private state.

### A pending run whose effects are all answered ends with an `Internal` error, unless its main chain waits for a message

A `Step::Pending` with an empty effect list, while every earlier effect is answered, shows that the loop lost an effect. The loop ends the run with an `Internal` error: "the effect loop has nothing to await for a pending run". Because the run never returned `Step::Done`, the report's unread list holds only messages the loop had not yet delivered to the run; messages the run already took into its inbox are omitted. The Engine ends its own stalls with the code `stalled` or `internal`; see [The Engine](engine.md).

When the main chain, the run's root task, waits on its inbox of sent messages, `Step::Pending` sets `waiting_for_input`, and the loop waits for a `RunControl::send` or a cancel. The same applies to a run whose `has_user` is `false`, since a Host may still call `RunControl::send` from code.

### Archive the catalog before the first step

The Harness inherits the broker's roles. `RunSetup::role_model` edits one binding. `RunSetup::role_models` replaces all roles, including earlier edits, so an empty map explicitly clears them.

For fresh runs and zero-record forks the Harness reads `InferenceBroker::catalog()` synchronously and archives the ordered descriptors and selection with ready metadata. It resolves roles by exact `ModelId`. If the map omits `default`, the Harness uses `RunSetup.selected_model` when supplied. Otherwise the default stays unbound regardless of catalog order. An ID that fails lookup ends the run with `RequirementsUnmet` and reason `model_absent`.

Replay starts from archived inputs. Stops, cancellation and catalog replacements share an ordered control stream. Each checkpoint identifies the accepted record count, checks since that record and phase. Order breaks ties even when steps emit zero records. A cut excludes notes at the cut. Only stops split drop groups. The adapter resolves snapshot attachments through the ancestor that owns them. Historical replacements update the Engine without releasing work.

The Harness checks which controls can still occur before releasing work. At `Waiting`, an `AfterStep` catalog switch, refusal or failure at the same record is overdue even if it names a higher check. Cancellation can still reach `AfterStep` at the current check: a tool can ask for a file while waiting and the next step can skip both stop checks.

With standalone `RunSetup::controls`, the Harness then releases and polls only tools, in issue order under the usual cap. It holds other requests, including submitted model rounds, until cancellation or a mismatch. A tool that depends on a held round can wait until the Host calls `RunControl::cancel`. Work already performed remains observable. With journal history, the recorded turn determines what happens next.

### Bind live requests at dispatch

The Harness delivers recorded answers directly to the Engine. It holds unanswered requests as `IssuedEffect` values until it has matched the prefix and applied the controls due before dispatch. At handoff the Harness installs a changed catalog and selection together and records the switch before releasing work. Offline work keeps the last saved snapshot. A mismatch or recorder refusal returns `RecorderFailed` from `Harness::run` before dispatch.

The Harness passes remaining requests to `Run::prepare_live` in issue order. Even when the broker supplies the last recorded catalog B, a request issued under A can still be waiting. The Engine [checks the request against B](models-and-conversations.md#check-the-request-lua-built). The Harness performs the prepared work or delivers `LiveWork::Answer` through the ordinary answer path. Unavailable routing ends the run outside `pcall` with the supplied error in `RunReport::result`. The Harness drops outstanding work and records `Dropped` answers.

If scalar `fast` now selects a different model, that model is the target for the next `fast` request, including one left unanswered at the cutoff. Catalog handles keep their exact ID. Saved list members also keep their original index and caller settings. Only a fresh lookup sees a reordered list. Prefix comparison checks the member's role and index and Lua's requested settings, ignoring deployment metadata. Live preparation requires the pinned ID in the replacement catalog. The Engine checks the role's requirements, settings and offers on the current deployment. A new request can send earlier conversation content to the current provider. The direct client rejects incompatible private or signed history before sending.

The Engine checks the loop's input limit because it knows the issuing conversation and its measured usage. The Harness checks cancellation and reports the actual binding and effective options immediately before calling `broker.infer`. The journal attaches the attempt to the answer and preserves the original request. A refusal during preparation answers the request without a provider attempt.

### A Host streams through a callback on its setup, and each Host owns its queue

A Host that shows a reply as it forms sets `RunSetup::streaming` to a callback. The Harness forwards text and reasoning deltas from a section's own live loop rounds as `(InferenceRound, StreamDelta)` in order. Argument fragments and interim usage stay out of this display. A nested `models.infer` supplies only its finished reply. Callbacks end when the future ends or is dropped. The journal records the final answer, so replay uses the same output even when the Host ignored all previews.

The callback is the simpler primitive, and each Host owns its queue. The Host chooses the queue's type, its capacity, what happens when it is full, and how much memory it may use, where a stream from the Harness would choose one answer for every Host. A Host that lags stops taking pieces in its own code, keeps the first part of the reply, and takes the rest from the finished reply.

The callback returns at once and never calls into the Harness. It runs inside the future that drives the run, so a callback that waits stalls every effect of the run. The Harness is not reentrant, so it promises nothing about a call to `RunControl::send`, `RunControl::stop_round`, or `RunControl::cancel` from the callback. A Host that reacts to a piece does so from its own code, outside the callback: the callback hands the piece to a channel, a flag, or a broadcast and returns, and the Host's own task then stops the round or cancels the run. A callback that panics ends its round as a broker that panics does: the Harness answers the round with an `Internal` error with a fixed message.

A caller-supplied timer avoids imposing a particular async runtime. A parked Plugin call wakes the loop rather than forcing repeated polling. File effects complete inline, so the loop can record the result before applying a stop.

## Installation and execution have different lifetimes

### The Host authorizes resources for each execution

On either builder, `with_resources` sets the Host's defaults for contract Plugins (and for Plugins loaded directly in a private set). Without it, a Host inherits the shared `PluginSet`'s installation resources; passing an empty `HostResources` explicitly replaces them. `HostResources::provide(name, read)` registers a reader for a JSON value under a vendor and name, such as `runvil/web-search`. An invalid or duplicate name returns `InvalidValue`.

`RunSetup::resources` replaces the entire run map. To inherit defaults, clone `host.resources()` and use `set` to insert or replace a reader or `remove` to omit one. The clone shares readers but owns its map. For restricted runs, build an explicit allowlist and consider what the Plugin already read at load and attachment.

The loader calls each `read` once per live operation (load, attachment, run start, Pack creation, native prelude open, render, and tool call) and lends the resulting JSON object text through `RvCall.resources`. Pack creation's snapshot is reused across preparation polls, and a tool call's first-step snapshot is reused across later steps. Restore, replay, help, and teardown receive `{}` without consulting readers. A `read` that returns nothing leaves its resource out of that snapshot, and a `read` that panics fails that operation before invoking the Plugin so cleanup still runs. A clone of a `HostResources` shares the functions, and its `Debug` lists the names and leaves the values out, because a value can hold a key.

A resource is read when a call starts so that a Host whose value changes has nothing more to do: the next call reads the new value, and no task of the Host hands changes on. `provide` takes a function alone, because a value that stays the same is a function that returns it. A resource is a JSON value because that is what crosses the contract: a Plugin in any language reads the text, where a Rust object would stay on the Host's side. [Tools and Packs](tools-and-packs.md) covers a Plugin's side.

### Each installation step returns a report independent of the load

`PluginSetBuilder::build` runs steps in order. The first accepted registration keeps its Pack id. A refusal leaves accepted Packs in place and later steps still run. The application decides whether to use the resulting set.

Each `PluginReport` owns the name, version and source of each successful contract Plugin and the step's errors. A rejected Pack appears as a failure alongside its Plugin's metadata. Discarding reports immediately or keeping them past teardown leaves the lifetime of every Plugin unchanged.

Relative paths resolve at build time. A directory step tries libraries in file-name order, accepts the first successful load of each Plugin name and reports individual failures while continuing with the rest. An unreadable directory produces one `PluginLoadFailed` with reason `directory`. Separate steps may load the same Plugin name.

`PluginReport::failures` follows file order so each library's diagnostics stay together. The Harness loads the directory before registration, but lists each Plugin's Pack refusals in declaration order at that library's position, before any failure from the next file.

`build()` runs foreign code. Opening a library runs its initialization code, and Rust cannot check that an entry point follows the C contract. A Host therefore names only libraries and entry points that it trusts.

## Recording is part of execution

Pair the recorder and history for one execution. Startup checks precede opening the recording. A refusal has a run ID only after the recorder accepts the start. `RunRecorder` calls and `RunHistory::prepared` complete synchronously. The Harness counts accepted records and control checks for both replay and live work.

Each request, answer or Host inbox input arrives with its borrowed evidence in `append_detailed`, so overlapping runs and out-of-order answers cannot exchange details. Wrappers must forward that evidence. A nested file position counts all records from zero. A copied receipt uses that position to retain the original observation without reading the file again.

The Harness can group adjacent events from one live step with `append_events`. The default forwards each to `append_event`. The journal adapter commits the group in one transaction when all its events can become visible together. Replay comparisons, observer callbacks and breakpoint decisions still see individual records at their original positions. A request commits before dispatch and its answer commits separately. Only inherited requests need a replay lookup.

Use `RunSetup::observe` for progress and traces, with `DiscardRecorder` when persistence is unnecessary. Publish the compact record, borrowed event and replay flag only after the append or prefix comparison succeeds. Keep private evidence with the recorder. An observer failure cannot invalidate a committed record. Report unread messages before terminal commit.

Persist the first observed cancellation independently of the next event because a canceled run may emit nothing else. For cancellation, `ControlPoint` counts completed checks at a position, including zero. For a stop it names the one-based check that acted on the stop. The Harness matches both against its own counters.

### The Harness writes every event, effect, and answer in loop order

The loop writes a step's events before it starts the step's effects, each effect before its performer starts, and each answer before the run resumes with it. A finished Engine run answers each effect once, including a `Dropped` answer for an effect issued and withdrawn in one step. An interruption can leave requests unanswered. A recorder that returns an error stops its run.

The journal saves the binding, options and actual tool definitions alongside each `Chat` request's message delta. A successful model answer keeps one copy of the ordered output the prompt received. Inspection and replay derive the compact answer from that output. A tool file answer keeps the observed result alongside the Engine's receipt, which may be only a byte count. The enclosing `ToolCall` has its own answer ([The Engine](engine.md)).

For a dispatched model call, the answer's `attribution` gives the deployment `slug`, configured `provider` (or server ID), `requested_model`, optional `reported_model` and status `answered`, `failed` or `dropped`. Record the role and original one-based member index when applicable. Take nonempty `effective` settings from the final request after tool checks. A request alone identifies neither a dispatch nor a reply. Inherited answers retain their attribution. If the fork inherits only the request, the new answer identifies the actual attempt, which can use a different provider. Agent inspection formats labels from that answer's descriptor, using request metadata only for a matching deployment.

The loop records a withdrawn effect because each `Chat` record names an earlier round by id, in its `after` field. With every effect recorded, the `Chat` records of one message list, in record order, are exactly its sends, and every `after` names a recorded round.

Events report progress rather than steering Engine execution. The Harness can still use an inbox event to record which delivery succeeded. Reuse the assistant reply event for single inference so consumers need only one reply representation.

### `RunMeta` identifies the logical start

`begin_run` receives `seed` and `started_at` and returns a `RunId` for later records. Each journaled fork has its own wall times and the parent's logical start. The journal saves the actual parsed sources when the row opens and marks setup ready after Pack preparation, before the first Engine step. Replay restores limits and user access. The archive supplies the initial catalog and selection, including role assignments.

### Recorded JSON reads back as the identical value

Every payload that the Harness passes to a recorder is JSON that parses back to the same value and prints as the same text. Object keys are sorted, numbers are finite, and the workspace enables the `float_roundtrip` feature of `serde_json`. `AGENTS.md` states the rule.

Replay compares the new run's observable history with the saved payloads. With the feature off, the float `3.9078000000000004` reads back as `3.9078`.

### The journal commits the result before checkpointing

The terminal transaction saves status, unread messages, result or reason and output files together. A pause uses the clean cutoff. The adapter releases the writer and then attempts a truncating WAL checkpoint for a file journal. A reader can keep the log busy past the bounded wait. The Host can retry `Journal::checkpoint` after that reader finishes, without rerunning the prompt. A main-file copy requires a successful checkpoint and idle writers through the copy.

Inspection and execution both require an exact journal format version match. Opening an incompatible file fails before any writes. Execution requires the saved setup and typed details for the chosen prefix, because consulting current services to fill a gap could repeat an action.

## Steering is distinct from cancellation

A stop is a call of its own because a cancel ends the run. Stopping the round lets the Host continue the conversation on the same run.

### `RunControl::send` queues text for the main chain, and `RunReport::unread` returns what the run left unread

`send` returns `true` when it queues the text in memory. A Host that needs crash recovery must keep its own copy until the journal records the text.
The next time the live loop waits, it accepts already-ready answers before delivering queued messages to the Engine. It records the delivery events and steps the run.
If the run exhausts its replay positions, the Engine returns any unaccepted text unread. The Harness records the failure without inventing a delivery event.
When a stop is raised as the loop takes the messages, the loop acts on the stop first and delivers them at a later wait, the next one unless another stop comes first.
Once the run has ended, `send` drops the text and returns `false`.
`RunReport::unread` lists the messages still in the inbox at the end and the ones that the loop left undelivered, so that a Host can return them to the person who sent them.

`send` applies only to the main chain: a sub-agent is a task in the same run, and only a run has a `RunControl`. [Tasks and fanout](tasks-and-fanout.md) covers what the main chain does with a message.

### A stop drops the effects in flight, and the run continues

`stop_round` raises a flag. When the loop sees it, the loop lowers the flag, aborts every effect in flight and every tool call waiting for a slot, and answers each `Dropped`. A tool call whose `ToolDescriptor` sets `survives_stop` continues. The cancel flag is still clear, so each Lua call that waited raises the canceled error, and a `pcall` around it lets the prompt continue.

The loop lowers the flag even when the set of effects in flight is empty, so a stop leaves every later effect untouched. A stop drops tool calls as well as model rounds, because a tool call in flight inside `models.loop` would otherwise continue, and the agent would still be busy after the stop.

### A stop raised before a send takes effect first

For a Host that calls `stop_round` and then `send`, the stop applies first: the loop drops the round in flight, `models.loop` raises the canceled error, and the message waits in the inbox for the chain's next read.
The loop checks for a stop as it takes a message and before the step that applies it, so a stop drops the round before the step applies the message.
The Engine withdraws a model round that is in flight when a message is delivered, and issues it again with the message.
A stop that the loop first sees after that step drops the reissued round unstarted, because the reissued round is the request that the Host stopped.

A message leaves tool calls running. To cut a long tool call short, the Host stops the round and then sends.

### Replay applies each stop at its original check

`RunRecorder::record_stop` receives the record count, the position and kind of the stop check, and how many effects the stop reached. The loop waits for the note before dropping work. A stop during a file operation takes effect after that operation and its answer. The note matters even when the stop reached nothing, because an answer delivered too soon can change which work a later stop reaches.

`Session::setup` restores these notes through `RunSetup::stops`. Only events, requests and answers advance the record count. A fork at `Record(n)` inherits stops with `after < n`, preserving the order of multiple stops at one position. A stop after exactly n records belongs beyond the cutoff. History holds later answers until the appropriate stop. A different check or count can fail replay with `RecorderFailed` and reason `stops_differ`.

### A journal breakpoint ends the run at a safe prefix

Breakpoints match live records only. A match inside a tool call, a file operation or a stop and its drops waits for a safe boundary across all tasks. `pause_seq` counts the records to keep, excluding subsequent cancellation cleanup. An explicit fork through unsettled work or into that cleanup fails with nearby safe positions. Inspection and file export can still use those record positions. This boundary protects the ordering of recorded operations; it cannot undo changes to external files or services.

### A cancel drops every effect and ends the run with the `canceled` error

`cancel` sets the run's `CancelHandle`. The loop answers every effect `Dropped`, including calls that survive stops and calls that wait for a slot, and steps the run to `Step::Done`. The Engine reads the same flag, and its `pcall` raises a caught error again while the flag is set, because a cancel is the only way to stop a runaway loop.

`CancelHandle::child()` returns a handle that its parent also cancels. A caller of the Engine can give each of several runs a child of one parent, so that one cancel of the parent ends them all. The Harness creates one handle for each run. Every task of a run shares the run's handle, so the handle cancels the run as a whole, and the owner of a single task stops it with `tasks.cancel`.

Each waiter on `CancelHandle::canceled()` registers separately on the handle and each ancestor before checking the flag. Canceling both a child and its parent can wake the same waiter twice before its next poll. The flag stays set.
