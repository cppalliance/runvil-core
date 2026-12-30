# Harness runner

`PluginSet::builder().build()` returns an `Arc<PluginSet>` and one report per installation step. The set keeps the loaded Plugins alive, including those with zero Packs. Reports contain only metadata and errors. `harness_runner::help(&set, &scopes)` (re-exported as `runvil_harness::help`) reads model-independent documentation and schemas before a Host attaches or a Pack is created; `PluginSet` also exposes `pack_catalog`, `pack_help`, and `tool_help`.

`HostBuilder::with_plugins` shares a set across Hosts. By default a Host builds a private set with the Harness built-ins. `Host::plugin_reports()` covers only direct installations on `HostBuilder`. Each Host attaches once per distinct load. A refusal affects that Plugin's Packs on that Host alone.

`Host::parse` uses the default finder. `Host::parse_with` uses one request's finder for the root prompt and all its links. Both check required Packs against installation and attachment results.

Each `Harness` drives one execution. The first eligible Pack begins a Plugin run shared by its siblings for that execution. `RunSetup` supplies the recorder, broker source, timer and file system. `RunSetup::resources` replaces the Host defaults even when empty.

Hosts use `runvil_harness` for the Harness, `runvil_context::InferenceBroker` for inference and `runvil_types` for `ToolDescriptor` and `Error`. The Harness itself works on any executor. Its services may require a particular runtime. Take `harness.control()` before `harness.run().await` to send messages, stop a round or cancel from outside the run.

The Harness calls `RunRecorder` synchronously on the polling thread. Drive the run on a Host worker if storage can block the application's event loop. Forward borrowed records and their `RecordDetail` together when wrapping a recorder. For progress after acceptance use `RunSetup::observe`.

The [scheduler](../../crates/runvil-scheduler/README.md) polls live futures inside the run's task. Only tool calls count toward the cap. The Harness decides which effects a stop or message withdraws, then cancels the group before waiting tools can start.

For a [journaled run](../runvil-harness-journal/README.md), pass either setup to `Harness::new`. `Harness::run` binds control and checks the prepared Packs before the first Engine step.

- `session.setup(broker, timer)` supplies a ready broker. The Harness reads its catalog synchronously.
- `session.setup_offline(reason, timer)` permits playback and model-free work. Live inference or rendering ends the run with `reason` outside Lua’s `pcall`.

Fresh runs and zero-record forks save the catalog and selection before stepping. Replay restores that snapshot and applies inherited switches at their recorded checkpoints. Offline continuations keep the last snapshot.

After prefix publication and control verification, the Harness commits any changed live snapshot before dispatch. Only unanswered requests rebind. They keep their IDs. Roles follow current assignments and catalog handles keep exact IDs.

`RunSetup::live_services` supplies `prepare_tool` and `prepare_render` independently of model routing. See [models and conversations](../../decisions/models-and-conversations.md) for model calls, tool turns and replay.
