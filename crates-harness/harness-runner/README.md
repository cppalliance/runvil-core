# Harness runner

`PluginSet::builder().build()` returns an `Arc<PluginSet>` and one report per installation step. The set keeps the loaded Plugins alive, including those with zero Packs. Reports contain only metadata and errors. `PluginSet::help` reads model-independent documentation and schemas before a Host attaches or a Pack is created.

`HostBuilder::with_plugins` shares a set across Hosts. By default a Host builds a private set with the Harness built-ins. `Host::plugin_reports()` covers only direct installations on `HostBuilder`. Each Host attaches once per distinct load. A refusal affects that Plugin's Packs on that Host alone.

`Host::parse` uses the default finder. `Host::parse_with` uses one request's finder for the root prompt and all its links. Both check required Packs against installation and attachment results.

Each `Harness` drives one execution. The first eligible Pack begins a Plugin run shared by its siblings for that execution. `RunSetup` supplies the recorder, broker, timer and file system. `RunSetup::resources` replaces the Host defaults even when empty. `RunSetup::pack_wrapper` wraps each application Pack once before readiness.

Clients use the public `runvil` API. The Harness itself works on any executor. Its services may require a particular runtime. Take `harness.control()` before `harness.run().await` to send messages, stop a round or cancel from outside the run.

For a [journaled run](../../crates/runvil-journal/README.md), pass `session.setup(broker, timer)?` to `Harness::new`. `Harness::run` binds control and checks the prepared Packs before the first Engine step. Replay uses the saved catalog and delivers recorded answers through the same loop as live work. `RunSetup::live_services` lets the Host prepare credentials and resources only when a model or tool call runs live.
