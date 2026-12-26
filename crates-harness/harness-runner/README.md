# Harness runner

`PluginSet::builder().build()` returns an `Arc<PluginSet>` and one report per installation step. The set keeps the loaded Plugins alive, including those with zero Packs. Reports contain only metadata and errors. `PluginSet::help` reads model-independent documentation and schemas before a Host attaches or a Pack is created.

`HostBuilder::with_plugins` shares a set across Hosts. By default a Host builds a private set with the Harness built-ins. `Host::plugin_reports()` covers only direct installations on `HostBuilder`. Each Host attaches once per distinct load. A refusal affects that Plugin's Packs on that Host alone.

`Host::parse` uses the default finder. `Host::parse_with` uses one request's finder for the root prompt and all its links. Both check required Packs against installation and attachment results.

Each `Harness` drives one execution. The first eligible Pack begins a Plugin run shared by its siblings for that execution. `RunSetup` supplies the recorder, broker source, timer and file system. `RunSetup::resources` replaces the Host defaults even when empty.

Hosts use `runvil` for the Harness and import shared types such as `InferenceBroker`, `ToolDescriptor`, and `Error` directly from `runvil_types`. The Harness itself works on any executor. Its services may require a particular runtime. Take `harness.control()` before `harness.run().await` to send messages, stop a round or cancel from outside the run.

For a [journaled run](../../crates/runvil-journal/README.md), pass either setup to `Harness::new`. `Harness::run` binds control and checks the prepared Packs before the first Engine step.

- `session.setup(broker, timer)` takes a ready broker. A fresh run or a fork at record zero uses its model selection and catalog.
- `session.setup_deferred(services, timer)?` requires saved models. A resume, even before the first record, or a fork with a recorded prefix restores roles and catalog with either setup.

Replay delivers recorded answers in order. Only after history permits a live round and binds its exact model does the Harness await `LiveServices::resolve_broker` for a deferred source. It calls `infer` directly on the returned broker. A lookup failure answers the round with that error. Cancellation during lookup prevents dispatch. Recorded and stopped rounds skip both operations.

Deferred services also prepare live tools and renders. `RunSetup::live_services` overrides `prepare_tool` and `prepare_render` independently of the broker source. See [shared inference](../../docs/inference.md) for model calls, tool turns and replay.
