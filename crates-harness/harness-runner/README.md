# Harness runner

`PluginSet::builder().build()` returns an `Arc<PluginSet>` and one report per installation step. The set keeps the loaded Plugins alive, including those with zero Packs. Reports contain only metadata and errors. `PluginSet::help` reads model-independent documentation and schemas before a Host attaches or a Pack is created.

`HostBuilder::with_plugins` shares a set across Hosts. By default a Host builds a private set with the Harness built-ins. `Host::plugin_reports()` covers only direct installations on `HostBuilder`. Each Host attaches once per distinct load. A refusal affects that Plugin's Packs on that Host alone.

`Host::parse` uses the default finder. `Host::parse_with` uses one request's finder for the root prompt and all its links. Both check required Packs against installation and attachment results.

Each `Harness` drives one execution. The first eligible Pack begins a Plugin run shared by its siblings for that execution. `RunSetup` supplies the recorder, broker source, timer and file system. `RunSetup::resources` replaces the Host defaults even when empty.

Hosts use `runvil` for the Harness and import shared types such as `InferenceBroker`, `ToolDescriptor`, and `Error` directly from `runvil_types`. The Harness itself works on any executor. Its services may require a particular runtime. Take `harness.control()` before `harness.run().await` to send messages, stop a round or cancel from outside the run.

For a [journaled run](../runvil-harness-journal/README.md), pass either setup to `Harness::new`. `Harness::run` binds control and checks the prepared Packs before the first Engine step.

- `session.setup(broker, timer)` takes a ready broker for any session. Fresh runs, forks at record zero and resumes interrupted before Pack preparation need this form for discovery.
- `session.setup_deferred(services, timer)?` works when `session.replay_ready()?` is true. A resume can be ready before the first record if startup saved the prepared Packs.

Replay uses recorded decisions, catalog observations and answers in task order. New queries after the cutoff read the current local catalog from `InferenceBroker::local_catalog()` or `LiveServices::local_models()`, empty when unavailable. Recorded model calls can replay offline.

After the prefix and stops match, the first live render or model round uses the ready broker or awaits `LiveServices::resolve_broker()`. Live requests share that broker and catalog. The Harness resolves each requested role against current choices, including a round left unanswered at the cutoff. A catalog handle keeps the exact model Lua selected. Lookup failure or cancellation prevents inference.

Deferred services also prepare live tools and renders. `RunSetup::live_services` overrides `prepare_tool` and `prepare_render` independently of the broker source. See [shared inference](../../docs/inference.md) for model calls, tool turns and replay.
