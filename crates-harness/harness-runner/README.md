# Harness runner

`PluginSet::builder().build()` returns an `Arc<PluginSet>` and one report per installation step. The set keeps the loaded Plugins alive, including those with zero Packs. Reports contain only metadata and errors. `harness_runner::help(&set, &scopes)` (re-exported as `runvil_harness::help`) reads model-independent documentation and schemas before a Host attaches or a Pack is created; `PluginSet` also exposes `pack_catalog`, `pack_help`, and `tool_help`.

`HostBuilder::with_plugins` shares a set across Hosts. By default a Host builds a private set with the Harness built-ins. `Host::plugin_reports()` covers only direct installations on `HostBuilder`. Each Host attaches once per distinct load. A refusal affects that Plugin's Packs on that Host alone.

`Host::parse` uses the default finder. `Host::parse_with` uses one request's finder for the root prompt and all its links. Both check required Packs against installation and attachment results.

Each `Harness` drives one execution. The first eligible Pack begins a Plugin run shared by its siblings for that execution. `RunSetup` supplies the recorder, broker source, timer and file system. `RunSetup::resources` replaces the Host defaults even when empty.

Hosts use `runvil_harness` for the Harness, `runvil_context::InferenceBroker` for inference and `runvil_types` for `ToolDescriptor` and `Error`. The Harness itself works on any executor. Its services may require a particular runtime. Take `harness.control()` before `harness.run().await` to send messages, stop a round or cancel from outside the run.

The Harness calls `RunRecorder` synchronously on the polling thread. Drive the run on a Host worker if storage can block the application's event loop. Forward borrowed records and their `RecordDetail` together when wrapping a recorder. For progress after acceptance use `RunSetup::observe`.

The [scheduler](../../crates/runvil-scheduler/README.md) polls live futures inside the run's task. Only tool calls count toward the cap. The Harness decides which effects a stop or message withdraws, then cancels the group before waiting tools can start.

For a [journaled run](../runvil-harness-journal/README.md), pass either setup to `Harness::new`. `Harness::run` binds control and checks the prepared Packs before the first Engine step.

- `session.setup(broker, timer)` takes a ready broker for any session. Fresh runs and forks at record zero need this form for discovery.
- `session.setup_deferred(services, timer)?` works when `session.replay_ready()?` is true. The saved setup supplies the prepared Pack manifest.

To continue an interrupted prompt, fork it. Replay holds requests as data and supplies recorded decisions, catalog observations and answers in order. After the recorder publishes the verified prefix, outstanding requests keep their IDs and become eligible for live dispatch. New queries read the current local catalog from `InferenceBroker::local_catalog()` or `LiveServices::local_models()`, empty when unavailable.

The Harness prepares the broker and catalog once at fresh startup or after the prefix and stops match, before dispatching live model work. Fully replayed runs and continuations using only local queries or tools skip broker preparation. If setup fails, the Harness records drops for pending requests and returns the setup error in `RunReport::result`, outside Lua's `pcall`. Each live request resolves its role against the prepared choices, including a round left unanswered at the cutoff. A catalog handle keeps the exact model Lua selected.

Deferred services also prepare live tools and renders. `RunSetup::live_services` overrides `prepare_tool` and `prepare_render` independently of the broker source. See [models and conversations](../../decisions/models-and-conversations.md) for model calls, tool turns and replay.
