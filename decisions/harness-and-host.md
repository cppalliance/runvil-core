# The Harness and the Host API: design decisions

This page covers the `runvil` crate, `Host`, `RunSetup`, one Harness for each run, the effect loop, inference brokers, the timer, what a Host hands a Rust Plugin, the resources a Host offers the Plugins of the C contract, the recorder and run events, the run inbox from the Host's side, and stop and cancel. A Host is an application that runs prompts, and it depends on one crate, `runvil`. At startup it builds one `Host` through `Host::builder`, from a prompt finder and the Plugins that supply its Packs. For each run it fills a `RunSetup` with a recorder, an inference broker, a timer, a file system, and the run's settings, and creates one `Harness`. `Harness::run` is one future. It steps the Engine, performs each effect, writes every event, effect, and answer to the recorder, and returns a `RunReport`. A `RunControl` sends messages to the run, stops the work in flight, or cancels the run.

## 1. The layers and the `runvil` crate

### The Engine emits effects, the Harness performs them, and the Host decides policy

The root `AGENTS.md` defines the terms. The Engine, the `runvil-*` crates, parses a prompt, steps a run, and emits an effect each time the run needs a model reply, a Pack's render of the tools a section offers it, a Pack tool's result, a timer, or a file operation. The Harness, the `runvil` crate and the `harness-*` crates, steps the Engine, performs every effect, and records every run. A Host is an application such as Workshop, and it "makes every policy decision".

The Harness owns the effect loop because one ordered record of a run exists only if the Harness sees every effect and every answer. Replay and resume, which are planned work, depend on the same condition.

### A prompt names roles and Pack ids, and the Host binds both

A prompt file names a model by a role, such as `strong`, and a set of tools by a Pack id under `uses:`. The Host supplies the rest: its selected model fills the roles, its Plugins supply the Packs, and `RunSetup.vfs` is the file system that the run's tool calls work in.

### A Host depends on one crate, `runvil`

`runvil` re-exports the Harness, the Engine items a Host reads and builds, and the Rust Plugin API. `Harness`, `Host`, `HostBuilder`, `RunSetup`, `RunReport`, and `RunControl` are at the crate root, and the rest of the Harness is in `runvil::harness`, which includes the `PluginReport` of each step that loads Plugins, the `HostResources` a Host offers them, the stock prompt finders, and the stock offline broker. `runvil::plugin` has the Rust Plugin API of the crate `runvil-plugin`, such as `PackRegistry`, `Pack`, and `PackFactory`. The types of the C contract are in `runvil-plugin-sys`, outside `runvil`. Each re-export is at one path.

A Host names its Plugins on the builder. A Rust Plugin is a function, and the Host names it with `with_rust_plugin`. The Plugin `plugin-mcp` is a Rust function named `install`, and the function that the Host names calls it with the registry, the Host's list of MCP servers, and the handle of the Host's tokio runtime. A Plugin that follows the C contract is named by where it is: `with_plugin_dir` names each library Plugin of a directory, `with_plugin_file` names the library Plugin in one file, and `with_plugin` names a Plugin that is compiled into the Host, by its entry point. `with_resources` gives the builder the Host's `HostResources`, and every tool call of a Plugin of the contract is lent them, beside the call's origin and the requesting round's model (see Inference, the clock, and what a Host hands its Plugins). The `Host` keeps a `PluginReport` for each step that names a Plugin, which holds the Plugins that loaded and each failure.

The facade keeps `insert_plugin_dir`, a function of the loader, which fills a `PackRegistry` and returns a `PluginReport` directly (reporting an unreadable directory as a `directory` failure and recording per-file metadata failures without stopping sibling libraries, matching `HostBuilder::with_plugin_dir`). It is for code that fills a registry apart from a `Host`, such as a tool that lists what a Plugin directory holds.

The owner's goal: "I want the outside world to only see one runvil crate, not runvil-\*."

### `runvil` leaves out the Engine's stepping API

`runvil` omits the Engine items that step a run and perform its effects, among them `Run`, `Step`, `RunParams`, `Effect`, `EffectAnswer`, and the `cancel` module. Code that steps a run itself imports them from `runvil-engine`, as the Harness does, and a Host cancels through `RunControl`. `runvil` re-exports every other Engine name, including names that the existing Hosts leave unused.

### `harness-gateway-client` is a public Harness crate beside `runvil`

`harness-gateway-client` contains what a Host needs to use the Gateway: `GatewayBroker`, which implements `InferenceBroker`, and `provide_gateway_resources`, which offers the Gateway to the Plugins of the C contract (see Inference, the clock, and what a Host hands its Plugins). It also has `TokioTimer`, the stock timer of a Host that runs on tokio (see the same section), and it wraps `GatewayEndpoint` and `SecretString` so their constructors report failures as `runvil::Error`. The HTTP client, the wire code, and the fetch of the model list are in `gateway-client`, a repository of its own, which this crate depends on at a pinned commit. An outside crate may depend on `runvil` and `harness-gateway-client`. A program that wants only a client, without the Harness, depends on `gateway-client`. The Harness's other crates are private to the Harness.

The broker is a crate of its own because the Host supplies inference and `runvil` excludes tokio, so `runvil` leaves HTTP to the Host, and a Host that uses the Gateway still needs a standard Gateway broker. The client is a repository of its own because it does not need the Engine: it has plain types of its own, so a program that has nothing to do with the Harness can use it.

### The Harness's async code uses `futures-util`, and any executor can poll a run

`harness-runner`, the crate with the effect loop, uses `futures-util` for its async work, and a structural check fails when `runvil` or an internal Harness crate lists `tokio` under `[dependencies]`. A Host therefore awaits `Harness::run` on whichever executor it has.

A Host's own parts may still need a runtime: the docs of `GatewayBroker` and of `TokioTimer` state that their futures need tokio.

## 2. `Host`, `RunSetup`, and one Harness per run

### A Host builds one `Host` at startup, through `Host::builder`, and one `RunSetup` for each run

`Host::builder(prompts)` takes the Host's prompt finder and returns a builder. A `with_` method of the builder names one Plugin, or sets the resources that the Host offers its Plugins, and `build()` installs the Plugins in the order written, keeps one report for each, and returns the `Host` inside an `Arc`. The fields of `Host` are private, so `build()` is the one way to get a `Host`. `RunSetup` is a struct of public fields that the Host fills for each run.

A `Host` lives inside an `Arc` because every run shares it: `Harness::new` takes the `Arc`, and `Host::parse` only reads. Its Packs are fixed when `build()` returns, so the `uses:` check of a parse and the Packs of a later run agree.

`Host` contains what a parse reads and what every run shares. `RunSetup` contains what one run uses, which includes the services a run waits on: the recorder, the broker, and the timer.

### `Harness::new` takes the `Host`, a parsed `Prompt`, and the `RunSetup`, and `run` consumes the Harness

`Harness::new(host, prompt, setup)` creates the Harness for one run. `Harness::control()` returns a `RunControl`. `Harness::run()` takes the Harness by value and returns a `Send` future, so the Host takes the control first. A chat conversation is Workshop's own code around one run.

### `Host::parse` parses the prompt before a run exists, and a parse failure returns to the caller unrecorded

`Host::parse(name)` calls `Prompt::parse` with the Host's `PromptFinder`, which parses the named prompt and every prompt that the `prompts:` lists reach from it ([The Engine](engine.md)). It then checks the `uses:` list of each of those prompts against the installed Packs. It returns the parse error unchanged, or a `RequirementsUnmet` error that names each declared Pack that the Host lacks or that a Plugin inserted as unavailable. The line of a Pack that only a linked prompt declares starts with that prompt's name, as in `- review.md: web is unavailable: runvil/web is not installed`. A parse failure is unrecorded: the recorder's first call for a run is `begin_run`, inside `Harness::run`.

Only a Rust `install` inserts a Pack as unavailable. The loader drops every Pack of a contract Plugin whose load fails, so `Host::parse` reports each of them with the text `is not installed`, and the reason is in the Host's `plugin_reports()`.

### `Host::parse` returns the prompt behind an `Arc`, and every run of the prompt shares it

`Host::parse` returns an `Arc<Prompt>`, and `Harness::new` takes one. A Host that runs a prompt more than once parses it once and passes a clone of that `Arc` to each `Harness::new`. Runs that are in progress at the same time then hold the same parsed prompt, and a later run reuses that parse.

A parsed prompt is shared because a run only reads it. One parse compiles every Lua block and reads every prompt that the `prompts:` lists reach, so a parse or a copy for each run would repeat that work and hold the same prompts in memory again. A Host that wants a changed prompt file to take effect calls `Host::parse` again, and the runs that hold the earlier parse are unaffected.

### A prompt that lists other prompts needs a finder that serves each listed name

The Harness calls the Host's finder only inside `Host::parse`. One parse finds the named prompt and then each prompt that the `prompts:` lists reach, so the finder has to serve every one of those names. A listed name that the finder lacks fails the parse, and the failure is placed on the `prompts:` line of the prompt that lists the name.

`runvil::harness` has stock finders. `FindTextPrompt` serves one prompt from text, and `FindFilePrompt` serves one from a file. Each fails a find for any other name with the code `not_found` and the message `no prompt named {name}`, so the two fit a prompt that lists at most itself. `PromptSet` serves the prompts that a Host inserts as text, as files, and as directories, each file of a directory under its file name, such as `greet.md`. A Host whose prompts execute each other therefore gives its `Host` a `PromptSet`, or a finder of its own that serves each name.

`FindTextPrompt::new` and `FindFilePrompt::new` return the finder inside an `Arc`, because that is how a `Host` holds its finder, so a Host passes the result on as it is. Each of them is complete when it is made. A `PromptSet` is filled first, and the Host then puts it into an `Arc` and may keep a second handle for `rescan`.

A run that has started holds its parsed prompt and every prompt that one links, and an `execute` runs one of those. `PromptSet::rescan` lists the set's directories again, which affects what later parses find and leaves every run in progress as it is.

Every find happens in `Host::parse` because a stock finder reads a file with a blocking call, and a parse runs before the run's future exists. The rule holds for a prompt that executes others because the parse has read them all.

### `RunSetup::new` takes the recorder, the broker, and the timer, and every other field has a default

`RunSetup::new(recorder, broker, timer)` sets the required fields.
Every other field starts at a default: an empty in-memory file system in `vfs`, no selection in `selected_model`, the empty object `{}` in `args`, the default `RunLimits` in `limits`, 10 in `max_tool_calls_in_flight`, `false` in `has_user`, no callback in `streaming`, no seed in `seed`, so the Harness draws one, and no stops in `stops`.
The default limits include 24 loop rounds and 8 concurrent tasks.

`RunSetup::new` takes each service in the form in which the Host holds it: the service itself, an `Arc` of it, or an `Arc<dyn ..>` of its trait. A run shares each service, so the setup holds each one inside an `Arc`. `RunSetup::new` puts a service that arrives by itself into a new `Arc`, and it keeps an `Arc` that the Host hands over as it is. A Host that reads its recorder after the run therefore keeps a handle and hands over a clone of it, and the Host and the run hold the same recorder. The trait `IntoShared` names the forms, so a function of the Host takes a service in the same way.

The default of `args` is `{}`, which is what a caller sends when it leaves every argument out. A Host that leaves the field alone therefore starts a valid run of every prompt whose arguments are all optional.

The broker is a required argument because the Harness asks the broker of every run for its models before it prepares the run. A Host that leaves it out fails to compile. A Host that runs prompts without a model passes `OfflineBroker` (see Inference, the clock, and what a Host hands its Plugins), so the code that builds the setup says so. A broker that a Host could leave out would be missed only when a prompt first asks for a model. The timer is a required argument for a reason of the same kind (see Inference, the clock, and what a Host hands its Plugins).

### Each optional field of `RunSetup` has a method that sets it and returns the setup

Each field that `RunSetup::new` starts at a default has a method of the same name, which takes the setup, sets the field, and returns the setup. A Host writes a setup as one expression, as in `RunSetup::new(recorder, broker, timer).args(text).has_user(true)`. The method `selected_model` takes a `ModelId`, and the method `streaming` takes the Host's callback for the live pieces of a reply (see Inference, the clock, and what a Host hands its Plugins). The fields are public too, so a Host that holds a setup assigns a field directly.

The methods let a Host name only the fields it changes. The recorder, the broker, and the timer are set by `RunSetup::new` alone, because they are its required arguments.

### The Harness reads each `RunSetup` field once, and the run's tool calls work in the one file system that the setup holds

The Harness reads each field once per run. This matters most for `vfs`, the file system that the run's tool calls work in: the Harness performs every file request of the run's tool calls on that one file system. The run's store is outside it. The Engine makes each run an empty store of its own, which the run's own Lua fills and which ends with the run. The `Policy` of that file system, such as a `ModePolicy` in its Ask, Plan, or Agent mode, sees the file operations of tool calls. So does the operation sink that `VfsRefBuilder::on_op` installs. A store operation passes both by.

The Host chooses where the files of a run's tool calls are stored, because the Engine only executes the prompt, and each file request of a tool call works on the file system that the Engine's caller supplies. A Host's policy ends at that file system, and a store is outside it: a policy decides what a run's tools may do to the Host's files, and the store is the run's own memory. [Files and the VFS](files-and-the-vfs.md) covers the file system.

### The Harness passes `args` to the Engine as the Host set it, and the run's result is the report's `result`

`RunSetup.args` is the text of one JSON object, and the Harness passes it to the Engine unread. The Engine parses and checks the text at the run's first step ([The prompt language](prompt-language.md)), so text that fails the check ends the run with the code `args_invalid`, and the Host reads that error in `RunReport.result`. When the run ends with its final text, `RunReport.result` is that text: the value that the prompt returned, or the text `done` when the prompt returned nil or its walk ran past the last section. A prompt that built a file returns the file's text, and the Harness leaves the run's files unread after the run.

The Harness leaves the check to the Engine so that one piece of code decides what arguments a prompt takes, whichever caller starts the run.

A run has one way in, its arguments, and one way out, its result. The owner's rule: "If a prompt wants to return a file, it should return it as the string of its return value."

### `Harness::run` returns a `RunReport` for every run, and its one error is `RecorderFailed`

`RunReport` has the fields `run_id`, `result`, and `unread`. `result` is the final text or the `Error` that ended the run, and a cancel is the error whose code is `canceled`. The record begins before the model lookup, so a failed lookup and an early cancel each produce a report, except a failed lookup of a resumed run with stops left, which is refused. `Harness::run` returns `Err` in two cases, a recorder that refused a write and a resumed run whose stops differ from the ones its setup gave it, each with the code `RecorderFailed`. A report that a Host drops unread is a compiler warning, because a run that failed is an `Err` inside the report and an `Ok` from `Harness::run`.

The Harness delivers a failed prompt as a result that says why the prompt failed, the same way it delivers a text that the prompt produced through inference.

### The Harness draws each run's seed from the operating system

The Harness draws 32 random bytes for each run, builds a `RunSeed`, and passes it to the recorder in `RunMeta` and to the Engine.

The Engine derives the nonce of the untrusted-output envelope from the seed, and a structural check forbids random sources in every Engine crate, so the Harness makes the draw. A seed read from a clock would be guessable, and a guessable seed makes a guessable nonce. [Tools and Packs](tools-and-packs.md) describes the envelope.

A Host that resumes a run passes back, through `RunSetup::seed`, the seed that `RunMeta` gave its recorder, and the Harness uses it instead of drawing one.
The resumed run then derives the same nonce and the same `math.random` draws as the run it resumes, so it uses no nonce that the run had not used already.
A Host passes back only a seed that the Harness drew, because a seed it makes up may be guessable.

### The Harness waits for each Pack's `ready`, and a run that fails its start checks ends at the first step

Before the first step the Harness creates the run's Pack instances and awaits every instance's `ready` together, until all resolve or the Host cancels the run. Each Pack bounds its own `ready`, because a timeout in the Harness would be a policy that belongs to each Pack. `ready` is a method of the Rust trait `Pack`, and its default resolves at once. The C contract omits a readiness call, so a Pack of a contract Plugin is ready when `RV_PACK_NEW` returns, and the Packs that ship keep the default.

The run's first step checks the run's requirements. For a shortfall, such as a Pack whose factory refused this run, it ends the run with a `RequirementsUnmet` error that lists every gap. A cancel raised before or during the `ready` wait ends the run canceled before the Engine starts, dropping the Pack instances without calling `tools` and keeping any queued early messages in `unread`, the same way a cancel during model resolution does. [The Engine](engine.md) lists the checks.

## 3. The effect loop

### `Harness::run` is one future that polls every effect

The effect loop polls the future of every effect in flight inside the one future that `Harness::run` returned, on whichever thread polls that future.

The design sets a rule for every performer, which is a broker, a Pack, or a timer: return to the poll quickly, and send blocking work to the Host's own runtime. A performer that blocks stalls every other effect of the run, and the run's stop and cancel with them. The rule covers a performer's own work, such as a network request or a long computation. A file operation is synchronous by design, and the run waits for each one ([Files and the VFS](files-and-the-vfs.md)).

### The Harness answers each `Vfs` effect inline, on the thread that polls the run

A `Vfs` effect is one file operation, and the effect says who asked for it: the prompt's Lua or a tool call ([The Engine](engine.md)). The loop performs the operation itself and resumes the run before it waits again. The operations run one at a time, in the order the Engine issued them, whichever chain or tool call asked for each.

The prompt's Lua asks with a `store` call, and the operation works on a store of the run. A run has the store that it starts with, and one more for each `execute` ([Files and the VFS](files-and-the-vfs.md)). The Harness reaches a run's store only to perform the one operation of a `Vfs` effect. It leaves the store alone before the run and after it.

A tool call asks through the files of its context ([Tools and Packs](tools-and-packs.md)). The loop reads the requests of the calls in flight beside their answers and reports each one to the run with `Run::request_file`. The run issues the request as a `Vfs` effect that names the call, and the loop performs it on the file system of `RunSetup.vfs`, under the call's own identity and the Host's policy. The loop then resumes the run with a receipt of the outcome and hands the whole outcome to the call, which stays in flight throughout. The file operations of a call end when the call lands or is dropped: the loop drops a request that the call still makes, and answers `Dropped`, unperformed, a `Vfs` effect that the run issued for it. A panic of the Host's policy or storage inside an operation reaches the tool as a failed operation, and the run goes on.

With a recorder that answers at once, the loop goes from one file request to the next in one stretch, inside a single poll by the executor that polls the run. So after a bounded number of file requests it returns to that executor once, before it reports the next request. Which task the executor polls next is the executor's choice, so the return is one more chance for the Host's other tasks, one that stops or cancels the run among them, and the executor may still poll the run again first. An executor that takes its tasks in turn runs them then, so a tool call that keeps asking for files shares the thread with them. A file operation is one blocking call, so the loop returns only between operations, however long a backend takes.

The loop performs the operation itself because file operations are synchronous by design, so the outcome is ready when the call returns. The owner's reason: "all file I/O synchronizes the, the harness, and that's in line with our design. Our whole design of Runvil is a single-threaded. It's cooperative asynchrony." A store is memory. The owner's rule: "Every prompt starts with a, a memory store that's completely empty. And that's the only type of store there is. And it doesn't map to any file system path in the virtual file system." With the store closed to the outside, a run's result depends only on its prompt, its arguments, and its answers.

### The loop answers `Dropped` for a performer that panics

The loop catches a panic from a broker, a Pack, or a timer, logs it with the effect id, and answers the effect `Dropped`. A Pack's render that returns an error gets the same answer, logged with its cause. The Lua call that waited raises the canceled error, which a `pcall` can catch, and an uncaught one ends the run as canceled.

### The Harness sends each tool call to the Pack named by the id's first segment, and at most 10 run at once by default

The run's Pack instances perform every `ToolCall` and `Render` effect. The Harness finds the Pack from the first segment of the tool id and calls `Pack::call`. The lookup skips the run's tool catalog, because a model can call a model-only tool, which a Pack's `render` adds outside the catalog.

At most `RunSetup.max_tool_calls_in_flight` tool calls run at once, 10 by default, and the loop starts waiting calls lowest effect id first. The count is one for the whole run, so the tool calls of a prompt that an `execute` runs are in it with the calls of the run's own prompt. Chat, render, and timer effects start at once and are outside the count. [Tools and Packs](tools-and-packs.md) covers the cap's reasons and `Pack::call`.

### A tool call of a contract Plugin that waits is parked, and its Plugin wakes it

A tool call of a contract Plugin runs as a series of steps, and the Harness sends a step when the call's future is polled. A step that waits on something of the Plugin's own, such as a reply from the network or a timer, parks the call. The loop polls the call again when the Plugin wakes it, from whichever thread the Plugin wakes on, or when the answer to the call's file request is ready ([Tools and Packs](tools-and-packs.md)). A parked call costs the run no polls. It holds one of the run's tool call slots while it waits, and a stop or a cancel drops it at any time, as it drops any call in flight. A call that its Plugin never wakes therefore holds its slot until a stop or a cancel.

A parked call waits the way every other effect of the run waits, on a wake, so a run whose tools wait on the network or on a timer leaves the Host's threads idle.

### A pending run whose effects are all answered ends with an `Internal` error, unless its main chain waits for a message

A `Step::Pending` with an empty effect list, while every earlier effect is answered, shows that the loop lost an effect. The loop ends the run with an `Internal` error: "the effect loop has nothing to await for a pending run". The Engine ends its own stalls with the code `stalled` or `internal`; see [The Engine](engine.md).

When the main chain, the run's root task, waits on its inbox of sent messages, `Step::Pending` sets `waiting_for_input`, and the loop waits for a `RunControl::send` or a cancel. The same applies to a run whose `has_user` is `false`, since a Host may still call `RunControl::send` from code.

## 4. Inference, the clock, and what a Host hands its Plugins

### The Host supplies model inference as an `InferenceBroker`

`InferenceBroker` is a trait with the methods `models()`, `supports_streaming()`, and `chat(binding, messages, tools, options, round, on_piece)`. `models()` lists the models the Host offers. `supports_streaming()` says whether the broker hands the pieces of a reply to `on_piece` as the reply forms. `chat` runs one model round, takes an optional callback for the reply's pieces, and returns the finished reply, and the loop calls it for each `Chat` effect. The broker decides where it sends each round, so a Gateway change applies to the next round.

The Host supplies inference so that the Host's broker owns the Gateway's URL, its key, and its model catalog, and `RunSetup` needs only the broker. [Model calls and conversations](models-and-conversations.md) covers the request a round sends.

### The Harness picks the run's model once, and that model fills every role

Before it prepares the run, the Harness awaits `models()` until the broker answers or the Host cancels the run, so a broker may wait until it has a model. The Harness picks the model that `RunSetup.selected_model` names, or the first listed model when the field is `None`. A selection absent from the list ends the run with `RequirementsUnmet` and the reason `model_absent`. The Harness passes the Engine a role map that holds only `default`, so the picked model fills every role. Workshop's broker uses the wait: it answers once its catalog has a chat-capable model.

The map holds only `default` because `RunSetup` selects a model for the whole run, not for each role. A model for each role is planned work.

### `OfflineBroker` is the stock broker of a Host that runs prompts without a model

`runvil::harness` has a stock broker, `OfflineBroker`. Its `models()` lists an empty catalog, and its `chat` fails every round with the code `Unavailable`. A run over it that selects no model picks none, and the Harness passes the Engine an empty role map. A prompt that asks no model runs to its end. A `models.infer` or a `models.loop` raises an error of kind `model_required` before a round reaches the broker ([Model calls and conversations](models-and-conversations.md)). A run that selects any `ModelId` ends with `RequirementsUnmet`, because the list lacks the selection.

The Harness exports the broker because Hosts run prompts without a model: a tool that runs a prompt whose Lua does all the work, and a Host whose Gateway is not configured yet. Each would otherwise write the same broker and import the chat vocabulary of a round to do it. The Host still passes the broker to `RunSetup::new`, so a run without a model is a choice that the Host's code states.

### A Host streams through a callback on its setup, and each Host owns its queue

A Host that shows a reply as it forms sets `RunSetup::streaming` to a callback. The Harness hands the callback each piece of a section's own model round, with the round, in the order the model produced the pieces. A round that a nested `models.infer` runs hands the Host its finished reply alone. The Harness passes every piece on, and it neither buffers nor skips one. A broker that streams calls the `on_piece` callback of `InferenceBroker::chat` once for each piece, never after the round ends, and `supports_streaming()` tells a Host whether its broker does, for its display. The record contains the finished reply, as an `assistant_reply` event, and omits the pieces.

The callback is the simpler primitive, and each Host owns its queue. The Host chooses the queue's type, its capacity, what happens when it is full, and how much memory it may use, where a stream from the Harness would choose one answer for every Host. A Host that lags stops taking pieces in its own code, keeps the first part of the reply, and takes the rest from the finished reply.

The callback returns at once and never calls into the Harness. It runs inside the future that drives the run, so a callback that waits stalls every effect of the run. The Harness is not reentrant, so it promises nothing about a call to `RunControl::send`, `RunControl::stop_round`, or `RunControl::cancel` from the callback. A Host that reacts to a piece does so from its own code, outside the callback: the callback hands the piece to a channel, a flag, or a broadcast and returns, and the Host's own task then stops the round or cancels the run. A callback that panics ends its round as a broker that panics does: the Harness answers the round `Dropped`.

### The Host's `Timer` performs each sleep and stamps each run's start

`Timer` is a trait with the methods `sleep(duration)` and `now()`. `sleep` returns the future that the loop polls for a `Timer` effect. `now` returns the time that the Harness records as the run's start and passes to the Engine, and its default reads the system clock.

The timer is a required argument of `RunSetup::new`, so a Host that leaves it out fails to compile. A timer that a Host could leave out would be missed only at a timed wait inside a run. It is part of the setup because a run is what uses it: the Harness reads the run's start from it and performs the run's sleeps through it, and a parse never waits. A Host that only parses prompts therefore supplies no timer, and two runs of one Host may each have a clock of their own.

### `TokioTimer` is the stock timer of a Host that runs on tokio

`harness-gateway-client` has a stock timer, `TokioTimer`. Its `sleep` returns one `tokio::time::sleep`, so the future needs a tokio runtime with its timer, and its `now` is the trait's default. A Host on tokio passes `TokioTimer` to `RunSetup::new`, so the code that builds the setup still names the timer.

The timer is in `harness-gateway-client` because `runvil` excludes tokio, and the Gateway client is the public Harness crate that depends on tokio. Each Host on tokio would otherwise write that timer itself. A Host on another runtime implements `Timer` over that runtime's sleep.

### The Host hands a Rust Plugin what its Packs need as the arguments of `install`

A Rust Plugin is a function named `install` that inserts its Packs into the Host's `PackRegistry`. The signature of `install` is its own: it takes the registry and whatever else its Packs need from the Host, as plain arguments, and a Pack factory stores what its instances need. `plugin_mcp::install` takes the Host's list of MCP servers and the handle of the Host's tokio runtime. The Host names the Plugin on the builder with `with_rust_plugin`, as a function that is lent the registry and passes those arguments, as in `with_rust_plugin(move |packs| plugin_mcp::install(packs, servers, runtime))`. `build()` makes the registry and calls each such function in the order written. A function that returns an error leaves the `Host` built: the error is the one failure of that Plugin's report, and each Pack that the function inserted before the error stays. A contract Plugin is handed JSON values, the Host's resources (see the next entry), because a Rust object stays on the Host's side of the C contract. The bashkit Plugin and the web Plugin therefore each own a tokio runtime.

A plain argument is enough because a Rust Plugin is compiled into the Host and shares the Host's Rust types, and the compiler checks that the Host passes each argument. [Tools and Packs](tools-and-packs.md) covers a Pack's side.

### The Host fills one `HostResources`, and each tool call of a contract Plugin is lent them as text

`HostResources` holds what a Host offers the Plugins it loads through the C contract: JSON values under names of two segments, a vendor and a name, such as `runvil/web-search`. A Host makes one with `HostResources::new`, offers each resource with `provide(name, read)`, and passes the whole to the builder with `with_resources`. `read` is a function that returns the resource's value, or nothing when the Host has none to offer right now. `provide` refuses a name that is not a vendor and a name, and a name that is offered already, with an `InvalidValue` error that names it. A Host that loads nothing through the contract, or offers nothing, leaves `with_resources` out, and the builder then offers an empty one.

The Harness calls each `read` when a tool call of a contract Plugin starts, on the task that polls the run, so `read` returns at once. The call is lent the JSON text of one object that holds each value under its name, and every step of the call is lent that same text. A `read` that returns nothing leaves its resource out of that call, and a `read` that panics ends that one call as any panic in a call does. A clone of a `HostResources` shares the functions, and its `Debug` lists the names and leaves the values out, because a value can hold a key.

A resource is read when a call starts so that a Host whose value changes has nothing more to do: the next call reads the new value, and no task of the Host hands changes on. `provide` takes a function alone, because a value that stays the same is a function that returns it. A resource is a JSON value because that is what crosses the contract: a Plugin in any language reads the text, where a Rust object would stay on the Host's side. [Tools and Packs](tools-and-packs.md) covers a Plugin's side.

### `build()` loads every Plugin in the order written, and the `Host` keeps one report for each step

Each `with_` method of the builder stores one step, and `build()` does the work. It makes an empty registry and runs the steps in the order written, the Rust Plugins among them. The first Plugin that inserts a Pack id therefore keeps it, whatever kind of Plugin it is, and the order of the Host's source text is the order of the installs.

Each step that names a Plugin makes exactly one `PluginReport`, and `Host::plugin_reports()` returns them in the order written, so the third report belongs to the third such step. `with_resources` names no Plugin and makes no report. It applies to every Plugin of the contract that the builder loads, wherever in the chain it stands, because the loads happen in `build()`. A second call replaces the first.

Every kind of Plugin is reported in one way. A Plugin of the contract that loaded is in the report of its step, whether it came from a directory, from a file, or from an entry point. A library that did not load, an entry point that refused, and a Pack that the registry refused are each one failure of that report, and the Plugin of a refused Pack stays in it. The report of a Rust Plugin holds no Plugin, and the error that its function returned is its one failure. A directory that cannot be read is the one failure of its step, a `PluginLoadFailed` error with the reason `directory` and the directory as its path. After a failure, `build()` continues with the next step and returns the `Host`. A Host that must not start with a failed Plugin reads the reports and decides.

A path is read when `build()` runs, so a relative directory or file resolves against the working directory of that moment. Each step is one call of the loader. A Plugin name is therefore unique within one directory, and two steps may each load a Plugin of the same name. The registry then refuses the Packs of the second one, and each refusal is a failure.

The `Host` holds each Plugin that it loaded, through the reports, so a Plugin that inserted no Pack stays loaded for as long as the `Host` lives. `build()` also logs each report through `tracing` as it makes it: each loaded Plugin at the info level, and each failure at the warn level. A Host with a `tracing` subscriber therefore sees a load that failed, even when it never reads the reports.

`build()` runs foreign code. Opening a library runs its initialization code, and Rust cannot check that an entry point follows the C contract. A Host therefore names only libraries and entry points that it trusts.

The builder is a description because a Host then states all of its Plugins in one place and in one order, and the Harness installs them in one pass. The `Host` keeps the reports because the Plugins and the failures belong to the `Host` that was built from them: an application reads them from the object it already holds, and no second value has to be kept alive beside it.

### A Host offers the Gateway to contract Plugins with `provide_gateway_resources`

A Host that uses the Gateway offers it to the Plugins it loads through the C contract with one call, `provide_gateway_resources(resources, current)` of `harness-gateway-client`. `current` is a function that returns the Gateway to use right now, as the API root and the key that `GatewayBroker::new` takes, or nothing when the Host has no Gateway right now. The call offers each resource that the Gateway serves to Plugins. The Gateway serves them its web search, under the name `runvil/web-search`, and the value is a JSON object with the fields `version`, which is 1; `url`, the address of the Gateway's web search route under that API root; and `api_key`, the Gateway's key. Version 1 means that a Plugin sends the Gateway's web search request to `url` as the JSON body of a POST, with `api_key` as its bearer key, and reads the Gateway's web search reply. An entry that leaves `api_key` out means a request with no `Authorization` header, and the function always writes the key. A `current` that returns nothing leaves the entry out of that call. A second call on the same `HostResources` is refused, because the name is offered already. The search tool of the `web` Pack reads this entry ([Tools and Packs](tools-and-packs.md)).

`current` is a function because a Host's Gateway can move or stop. The Harness asks it as each tool call starts, so a call gets the Gateway of that moment. One call offers every resource so that a Gateway that serves Plugins a second thing changes this function and leaves each Host as it is. The entry holds an address and a key because a library Plugin links an HTTP client of its own and sends the request itself, where a search object of the Host would stay on the Host's side of the contract. The version is a field of the entry and is absent from the request body, because the Gateway refuses a body with a field it does not know. The name and the shape appear in this function and in the Plugin that reads the entry, because a Plugin builds independently of the Harness. The function is in `harness-gateway-client` because it is the one place in the Harness that reads the key out of the client's secret value, through the secret value's `expose_secret`. The entry holds the key as plain text, so every Plugin that is lent those resources can read it.

## 5. The recorder and run events

### The Host supplies the `RunRecorder` and receives a run's events through it

`RunRecorder` is a trait with the methods `begin_run(meta)`, `append(run, record)`, `append_event(run, record, event)`, `record_stop(run, stop)`, and `end_run(run, result)`.
`begin_run` returns a `RunId`, `append` adds the record of one effect or one answer, `append_event` adds the record of one event, `record_stop` notes a stop the loop acts on, and `end_run` closes the run.
The Host chooses the storage: `MemoryRecorder` stores runs in memory, and Workshop's recorder writes a Turso database.
Calls for different runs may overlap, so each recorder locks its own state.

A Host sees a run's events through its recorder: `append_event` is the one call in which the Harness passes an event to the Host. The call hands over the event's record and the event itself. Its default stores the record through `append`, so a recorder that only stores a run implements `append` and leaves `append_event` as it is. A recorder that wraps another recorder passes the call on to the `append_event` of that recorder.

The record is JSON because a store keeps it as text. The event itself is for a Host that shows a run's progress, or that stores a part of an event in a place of its own: such a Host reads the value, where it would otherwise parse the JSON of the record back. Both arrive in one call, so the recorder decides in which order it stores and shows an event, and it refuses an event as it refuses any write.

### The Harness writes every event, effect, and answer in loop order

The loop writes a step's events before it starts the step's effects, each effect before its performer starts, and each answer before the run resumes with it. Every effect record has exactly one answer record, and a dropped effect's answer is `Dropped`. The loop also records an effect that the same step issued and withdrew. The records are the only view of a run's store outside the run: each `Vfs` effect record holds its operation, and its answer record holds the outcome, which is enough to rebuild the store. The record of a `Vfs` effect that a tool call asked for names the call and holds the operation, with the bytes of a write. Its answer record holds a receipt, such as the number of bytes of a read, and the tool's own result is the answer record of its `ToolCall` ([The Engine](engine.md)). A recorder that returns an error stops its run.

The loop records a withdrawn effect because each `Chat` record names an earlier round by id, in its `after` field. With every effect recorded, the `Chat` records of one message list, in record order, are exactly its sends, and every `after` names a recorded round.

### Events are values that `Run::step` returns, and dropping them leaves the run unchanged

An `Event` is one thing that happened in a run, such as a section start, a model reply, or a tool result. `Run::step` returns the events beside the effects, and each has a `section` and a `provenance`, the task id with a sequence number. The Engine's docs state the contract: dropping every event "leaves a run's outputs, errors, and ordering" unchanged.

Events exist to show a run's progress: a run that reported only its result would be one silent call that lasts minutes. [The Engine](engine.md) lists the event kinds.

### A reply from `models.infer` is an `assistant_reply` event with `origin` set to `infer`

Every model reply produces one `assistant_reply` event. Its `origin` field is `chat` for a chat turn and `infer` for a `models.infer` call, so a Host reads one event kind and uses `origin` to separate the two.

A second event kind for `models.infer` replies would duplicate the reply payload, and every Host would have to learn it.

### `RunMeta` has the seed, a reserved flags field, and the start time

`begin_run` receives a `RunMeta` with the fields `seed`, `flags`, and `started_at`. `flags` is reserved for replay, and the Harness writes 0. The recorder issues the `RunId`, and every later record names the run by that id. The recorder receives every record under its run's id, so an event omits a name for its run. Workshop's recorder stores its own label for a run.

The `flags` field exists so that an Engine change that alters an exit rule or a protocol detail sets a flag, which a replay of the run reads.

### Recorded JSON reads back as the identical value

Every payload that the Harness passes to a recorder is JSON that parses back to the same value and prints as the same text. Object keys are sorted, numbers are finite, and the workspace enables the `float_roundtrip` feature of `serde_json`. `AGENTS.md` states the rule.

The rule exists for replay, which is planned work: a replay compares the results of a second run against the stored payloads, so each payload has to read back as the identical JSON value. With the feature off, the float `3.9078000000000004` reads back as `3.9078`.

### Record formats change in place, and every reader changes with them

A change to an event, a record, or `RunMeta` also changes every reader, and it leaves stored data as it is. `AGENTS.md` states the principle for the whole repository: "There are no users and no recorded runs, logs, or stored data to preserve, so backward compatibility does not matter".

## 6. The run inbox, stop, and cancel

### `RunControl` has the calls `send`, `stop_round`, and `cancel`

`RunControl` is a handle that the Host clones and calls from any thread. `send(text)` queues a message for the run's main chain. `stop_round()` drops the work in flight, and the run continues. `cancel()` ends the run.

A stop is a call of its own because a cancel ends the run. After a cancel, Workshop would have to start another run with an empty history, and the model would forget a conversation that Workshop still shows. The handle omits an unsend, since a message that `send` accepted is committed.

### `RunControl::send` queues text for the main chain, and `RunReport::unread` returns what the run left unread

`send` queues the text and returns `true`.
The next time the loop waits, it delivers each queued message to the Engine, records the events of the delivery, and steps the run.
When a stop is raised as the loop takes the messages, the loop acts on the stop first and delivers them at a later wait, the next one unless another stop comes first.
Once the run has ended, `send` drops the text and returns `false`.
`RunReport::unread` lists the messages still in the inbox at the end and the ones that the loop left undelivered, so that a Host can return them to the person who sent them.

`send` applies only to the main chain: a sub-agent is a task in the same run, and only a run has a `RunControl`. [Tasks and fanout](tasks-and-fanout.md) covers what the main chain does with a message.

### The events `inbox_message` and `inbox_waiting` tell the Host whether the main chain waits for input

The Engine emits `inbox_message` when a message enters an inbox and `inbox_waiting` when a chain starts to wait on an empty inbox. Both name the chain in their `provenance`, and the main chain is task `0`. A Host reads them as its recorder receives them: after `inbox_waiting` on task `0` the run waits for the person, and after the next `inbox_message` it continues.

### `RunSetup.has_user` says whether a person answers the main chain

A Host sets `has_user` to `true` when a person can answer the run's main chain, and the run then has the built-in `runvil/user` Pack. With `false`, the Harness marks that Pack unavailable with the reason "this run has no user", and the first step refuses a prompt that declares `uses: [user]`. [Tools and Packs](tools-and-packs.md) covers the `user` Pack.

### A stop drops the effects in flight, and the run continues

`stop_round` raises a flag. When the loop sees it, the loop lowers the flag, aborts every effect in flight and every tool call waiting for a slot, and answers each `Dropped`. A tool call whose `ToolInfo` sets `survives_stop` continues. The cancel flag is still clear, so each Lua call that waited raises the canceled error, and a `pcall` around it lets the prompt continue.

The loop lowers the flag even when the set of effects in flight is empty, so a stop leaves every later effect untouched. A stop drops tool calls as well as model rounds, because a tool call in flight inside `models.loop` would otherwise continue, and the agent would still be busy after the stop.

### A stop raised before a send takes effect first

For a Host that calls `stop_round` and then `send`, the stop applies first: the loop drops the round in flight, `models.loop` raises the canceled error, and the message waits in the inbox for the chain's next read.
The loop checks for a stop as it takes a message and before the step that applies it, so a stop drops the round before the step applies the message.
The Engine withdraws a model round that is in flight when a message is delivered, and issues it again with the message.
A stop that the loop first sees after that step drops the reissued round unstarted, because the reissued round is the request that the Host stopped.

A message leaves tool calls running. To cut a long tool call short, the Host stops the round and then sends.

### The recorder notes each stop, and a resumed run acts on it at the same point

The loop hands its recorder each stop it acts on through `RunRecorder::record_stop`, before the answers of the effects the stop drops.
The note holds how many records the run had handed the recorder, which of the loop's checks for a stop since that record acted on it, the kind of that check, and how many effects the stop reached, in flight or waiting for a slot, those the step withdrew included.
An effect of the step that the loop drops before it starts, in the same step or the next one, is not counted.
The loop checks for a stop before each step, after each step before its effects start (except around the step right after it hands the run a tool call's file request), and while it waits, and a wait counts as one check however often it wakes with nothing to do.
A stop before a step that answered any effect is followed by another check before that step, because a Host that resumes the run frees the answer that comes after a note once the loop notes it, so the resumed loop takes inside the stop an answer the first run took at a later wait.
A stop the loop sees as it takes messages is noted as the check of that wait, and the messages go back to the front of the queue, because a Host that resumes the run sends them again together at the first one's record.
If the main chain starts another model round first, the message then withdraws and reissues it, which costs one model request, or, when that round's answer is ready at its first poll, the run takes the answer without the message, which waits for the chain's next read; that needs a stop raised from another thread just before the loop takes the message.
A message that waits for the step that a landed `Render` of the main chain resumes goes to the run before the loop checks for a stop again, so a stop raised while the loop records that step's effects is acted on after the message, and its drops are recorded after the message's event.
A stop the loop sees as it takes a tool call's file request is noted the same way, and the request stays with the call, so the run never issues the operation, unless the call survives stops, in which case the loop takes the request at a later wait.
Once the loop hands a request to the run, it checks for a stop again only after it records the request's file effect and its answer, because a Host can ask for a file again only from that record.
So a stop raised after the loop handed a request to the run, from another thread or while the recorder writes that request's records, lets that one operation run, and drops the call after it unless the call survives stops.
The loop waits for `record_stop` before it drops anything, so a stop takes effect one recorder call later, and a recorder that refuses the note ends the run with the recorder's error before anything is dropped.
The loop lowers the stop before it writes the note, so a stop raised while it writes the note or drops what the first one reached stays raised, and the loop notes it and acts on it at its next check, before the effects that check reaches are polled.
A Host that resumes a run passes the notes back through `RunSetup::stops`, and the loop acts on each one at the check it names, as if the Host had raised a stop just before it.
The loop reaches that check when the resumed run gets the same seed, the same start time, the same setup apart from its stops, and the same answers at the same records.
Each answer whose record comes after a note must reach the run only after the loop has noted that stop again.
Tool calls must ask for the same files, and each file request must be made once the run has handed the recorder the records before the one that shows it, and not earlier.
Messages whose records follow each other with no note between them must be sent together once the run has handed the recorder the records before the first of them, and not earlier, because a wait delivers every message it took before the next step.
The waits where a message lands beside answers, below, are the exceptions to that message timing.
The loop refuses the run as `RecorderFailed`, with the `Reason` fact `stops_differ` and a message that names the note and what differed, and the run's own error as its cause when the run ended with one, when it passes a note, reaches a note's check with another kind or another count of effects, waits where a note at the same record names a later check, or ends with a note left, a failed model lookup included, because the resumed run then took another path.
`Harness::run` keeps that refusal's `Reason` fact and prose on the `RecorderFailed` error it returns.
Once the run's cancel flag is set, the loop stops refusing a passed note, another kind, another count, or a wait at a note's record; a run that ends with a note left is exempt only when the flag is set and its result is the `canceled` error, so a canceled resume ends with its recorded `canceled` error, while a run that a stop alone ended `canceled`, and a canceled run that ended with another result, are refused.
The Host withholds those answers because an answer that lands first takes the note's place.
For a note that reached nothing the records then still match, and the refusal for a passed note shows the difference.
A stop the Host raises while the loop still holds notes is noted where the loop sees it, like any other stop, so the resumed run holds a note its first run did not, unless the loop sees it at a note's check, where the two are one stop.
So a Host that lets its user stop a resumed run holds that stop until the loop noted every stop of `RunSetup::stops`.
A message the loop takes at a wait where answers land beside it is recorded after those answers, so a Host that sends each message at its own record replays that wait without the message, and the resumed run diverges.
That needs the message and the answers to arrive before the loop wakes for the first of them, or while it answers the ones already landed, and the recorder gets no note of such a wait today.
When one of those answers is the main chain's `Render`, the message is recorded after the events and effects of the step that answer resumes, and a resumed run that answers an effect in that step without waiting diverges there too.
A stop reaches only the effects in flight when the loop sees it, so its drops depend on the moment the loop sees it, and no record of the run alone shows that moment.
The loop notes no cancel, so a Host that resumes a run cut between a cancel's drops and the run's end replays those drops without the cancel, and the run takes another path.
The default of `record_stop` does nothing, so a recorder that only stores records needs no change, and a recorder that wraps another passes the call on.

### A cancel drops every effect and ends the run with the `canceled` error

`cancel` sets the run's `CancelHandle`. The loop answers every effect `Dropped`, including calls that survive stops and calls that wait for a slot, and steps the run to `Step::Done`. The Engine reads the same flag, and its `pcall` raises a caught error again while the flag is set, because a cancel is the only way to stop a runaway loop.

`CancelHandle::child()` returns a handle that its parent also cancels. A caller of the Engine can give each of several runs a child of one parent, so that one cancel of the parent ends them all. The Harness creates one handle for each run. Every task of a run shares the run's handle, so the handle cancels the run as a whole, and the owner of a single task stops it with `tasks.cancel`.

### `Host::help` synthesizes Markdown documentation on the cold path

`Host::help` renders Markdown for any slice of `HelpScope` values (`Index`, `All`, `Engine`, or `Topic`), defaulting an empty slice to `Index`. The Engine supplies its language overview and built-in global docs under the synthetic `engine` scope (`engine/language` and `engine/<global>`), each Pack supplies full tool JSON schemas through `Pack::tools`, and Plugins supply optional Lua/native prelude Markdown and per-tool authoring notes on demand through `PackFactory::help` and `PackFactory::tool_help` (`RV_PACK_HELP` across the C contract). Normal prompt runs copy no help bytes and leak no help text onto the heap, and headings inside Pack, Engine, and tool Markdown shift down cleanly into the synthesized document without modifying fenced code blocks.

## 7. Planned work

Each of these items is still to be built.

- **Replay and resume.** A driver that builds a run from a recorded seed and start time, passes the recorded answers to `Run::resume`, the messages to `Run::deliver`, and the file requests of tool calls to `Run::request_file`, and reports where the second run diverges.
  Today the recorder receives the seed, the start time, every answer, every message, each file request of a tool call as the record of its `Vfs` effect, and each stop the loop acts on through `record_stop`.
- **A model for each role.** Today `RunSetup` has a `selected_model`, which fills every role.
- **Small records for large answers.** Today an answer record stores the whole tool output, or the whole file text for a `store` call, so the record contains a copy of everything a script reads. For a file operation of a tool call the answer record holds a receipt, such as the number of bytes of a read.
- **Request limits for a Host.** Today `GatewayBroker` always gives a chat round a receive timeout of 120 seconds and a reply cap of 16 MiB. Its model list request has the same cap and waits as long as the Gateway takes to answer.
- **A step hook.** Pack code that rewrites an effect or its answer between `Run::step` and the performers. Today the loop starts each effect as `Run::step` returned it and resumes the run with each answer as its performer returned it.
- **More for a Host to hand its Packs.** Secrets, a schedule, a model client for Packs, and the parent environment of a sub-run. Today a library Plugin is lent the Host's resources, such as the Gateway's web search, which a shipped Pack reads.
- **One Plugin API.** `mcp` as a Plugin that follows the C contract, which a Host names with `with_plugin`, and with it contract functions for configuration, an unavailable Pack with its reason, and the origin of a call, and something in place of the runtime handle that the Host passes to `install`. Today the Plugin is a Rust function named `install`, compiled into the Host, which takes its list of servers and the Host's runtime handle as arguments ([Tools and Packs](tools-and-packs.md)).
- **Approvals.** An approval as an effect of its own, with the dialog in the Host. Today the effect kinds are `Chat`, `Render`, `ToolCall`, `Vfs`, and `Timer`. When the `Policy` of `RunSetup.vfs` returns `Ask` for a file operation of a tool call, the file system refuses it with `VfsError::ApprovalRequired`, and a store operation passes the `Policy` by.
- **Requirement gaps before a run.** A call that returns every gap as data before a run exists. Today `Host::parse` reports missing Packs, and every other gap ends a run with a `RequirementsUnmet` error.
