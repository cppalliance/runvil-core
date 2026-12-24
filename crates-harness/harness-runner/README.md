# Harness runner

`PluginSet::builder().build()` returns an `Arc<PluginSet>` and one report per installation step. The set keeps the loaded Plugins alive, including those with zero Packs. Reports contain only metadata and errors. `PluginSet::help` reads model-independent documentation and schemas before a Host attaches or a Pack is created.

`HostBuilder::with_plugins` shares a set across Hosts. By default a Host builds a private set with the Harness built-ins. `Host::plugin_reports()` covers only direct installations on `HostBuilder`. Each Host attaches once per distinct load. A refusal affects that Plugin's Packs on that Host alone.

`Host::parse` uses the default finder. `Host::parse_with` uses one request's finder for the root prompt and all its links. Both check required Packs against installation and attachment results.

Each `Harness` drives one execution. The first eligible Pack begins a Plugin run shared by its siblings for that execution. `RunSetup` supplies the recorder, broker, timer and file system. `RunSetup::resources` replaces the Host defaults even when empty. `RunSetup::pack_wrapper` wraps each application Pack once before readiness.

The Harness steps the Engine, performs each effect, returns each answer and records the run. Any async runtime can drive it. The Host can send a message, stop a round or cancel the run from outside its future. Clients reach this crate through the Harness's public API.
