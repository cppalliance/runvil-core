//! A caller can name shared installation and execution types via the facade.

use std::sync::Arc;

use runvil_harness::harness::{
    AttachedPlugins, Attachment, HostResources, PackCatalog, Plugin, PluginRun, RunHandle,
};
use runvil_harness::{Host, PluginSet, PluginSetBuilder, SharedHostBuilder};
use runvil_types::Error;

#[test]
fn shared_and_standalone_handles_are_compatible() -> Result<(), Error> {
    let builder: PluginSetBuilder = runvil_host::PluginSet::builder();
    let (set, _) = builder.build();
    let shared: SharedHostBuilder = Host::from_plugins(Arc::clone(&set));
    let host = shared.build_selected(&[])?;
    let resources: &HostResources = host.resources();
    let attached: AttachedPlugins = set.attach_with(resources);
    let _: PluginRun = attached.begin_run(resources.clone());
    let _: fn(&PluginSet, &str) -> Result<PackCatalog, Error> = PluginSet::pack_catalog;
    let _: fn(&Arc<Plugin>) -> Result<Arc<Attachment>, Error> = Plugin::attach;
    let _: fn(&Arc<Attachment>, HostResources) -> Result<Arc<RunHandle>, Error> =
        Attachment::begin_run;
    assert!(host.plugin_reports().is_empty());
    Ok(())
}
