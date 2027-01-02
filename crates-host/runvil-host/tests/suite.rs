#![cfg(test)]
//! Public API suite for the `runvil-host` facade: exercises Plugins, VFS,
//! client endpoints, `KeyStore`, `RegistryClient`, and `provide_web_search`
//! through public `runvil_host` paths alone.

use runvil_host::client::{
    BaseUrl, Dialect, Endpoint, Model, ProbeConsent, ToolProbeOutcome, WebSearchResource,
    provider_by_name,
};
use runvil_host::daemon::{DEFAULT_PORT, DaemonConfig, current_build_id};
use runvil_host::keys::KeyStore;
use runvil_host::mcp_registry::RegistryClient;
use runvil_host::plugin::ToolContext;
use runvil_host::vfs::{MemoryBackend, VfsOp, VfsOutcome, VfsRef};
use runvil_host::{HostResources, PluginSet, provide_web_search};
use runvil_plugin_sdk as sdk;
use runvil_types::{
    BoxFuture, Error, InferenceOptions, SecretString, ToolCallOrigin, ToolCaller, ToolId,
};
use serde_json::json;

struct SearchPlugin;

struct SearchPack;

impl sdk::Plugin for SearchPlugin {
    const NAME: &'static str = "acme-search";
    const VERSION: &'static str = "0.1.0";
    const PACKS: &'static [sdk::PackInfo] =
        &[sdk::PackInfo::new("acme/search").description("Standalone Host search fixture")];

    fn load(_resources: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }

    fn new_pack(&self, _pack: &str, _resources: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(SearchPack))
    }

    fn tools(&self, _pack: &str) -> Vec<sdk::ToolInfo> {
        vec![sdk::ToolInfo::new(
            "find",
            "Reads a file and checks search resource.",
            json!({"type": "object", "properties": {}}),
        )]
    }
}

impl sdk::Pack for SearchPack {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![sdk::ToolInfo::new(
            "find",
            "Reads a file and checks search resource.",
            json!({"type": "object", "properties": {}}),
        )]
    }

    fn call<'a>(
        &'a self,
        call: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        let has_search = call.resources().contains("runvil/web-search");
        Box::pin(async move {
            let bytes = call.read("/notes.txt").await.expect("reads fixture file");
            let text = String::from_utf8_lossy(&bytes);
            Ok(sdk::ToolOutput::trusted(format!(
                "file={text} search={has_search}"
            )))
        })
    }
}

struct VfsFiles(VfsRef);

impl runvil_host::plugin::ToolFiles for VfsFiles {
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, runvil_host::vfs::VfsError>> {
        let result = self
            .0
            .acquire(runvil_host::vfs::Origin::new("suite"))
            .and_then(|access| access.perform(&op));
        Box::pin(async move { result })
    }
}

struct LocalPack;

impl sdk::Plugin for LocalPack {
    const NAME: &'static str = "local";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/local")];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(Self))
    }

    fn tools(&self, _: &str) -> Vec<sdk::ToolInfo> {
        sdk::Pack::tools(self)
    }
}

impl sdk::Pack for LocalPack {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![sdk::ToolInfo::new(
            "echo",
            "Echo.",
            json!({"type":"object"}),
        )]
    }

    fn call<'a>(
        &'a self,
        _: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        Box::pin(async { Ok(sdk::ToolOutput::trusted("local-ok")) })
    }
}

#[tokio::test]
async fn host_facade_composes_plugins_vfs_resources_keys_client_and_registry() {
    let (set, reports) = PluginSet::builder()
        .with_plugin(sdk::entry::<SearchPlugin>)
        .with_plugin(sdk::entry::<LocalPack>)
        .build();
    assert!(reports.iter().all(|r| r.failures().is_empty()));

    let vfs = VfsRef::builder().mount("/", MemoryBackend::new()).build();
    vfs.acquire(runvil_host::vfs::Origin::new("setup"))
        .expect("acquires VFS")
        .write("/notes.txt", b"ready")
        .expect("writes fixture file");

    let mut resources = HostResources::new();
    provide_web_search(&mut resources, || {
        Some(WebSearchResource::brave(
            SecretString::new("bsa-suite-token").unwrap(),
        ))
    })
    .expect("registers Brave resource");

    let attached = set.attach();
    let mut run = attached.begin_run(resources);
    let search = run.pack("acme/search").await.expect("opens C Pack");
    let local = run.pack("acme/local").await.expect("opens local Pack");

    let files = VfsFiles(vfs);
    let origin = ToolCallOrigin::new("main", ToolCaller::Script);
    let find_id = ToolId::parse("search/find").unwrap();
    let out = search
        .call(ToolContext::new(&find_id, &origin, &files), json!({}))
        .await
        .expect("calls C tool");
    assert_eq!(out.into_text(), "file=ready search=true");

    let echo_id = ToolId::parse("local/echo").unwrap();
    let local_out = local
        .call(ToolContext::new(&echo_id, &origin, &files), json!({}))
        .await
        .expect("calls local tool");
    assert_eq!(local_out.into_text(), "local-ok");

    // KeyStore, Client/Endpoint, and RegistryClient are all reachable from `runvil-host`.
    let keys = KeyStore::in_memory();
    assert!(keys.endpoints().unwrap().is_empty());

    let endpoint = Endpoint::new(
        "local",
        provider_by_name("openai").unwrap(),
        BaseUrl::new("http://127.0.0.1:8080/v1").unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(endpoint.dialect(), Dialect::OpenAi);
    let model = Model::from_endpoint(endpoint, "gpt-5.4-mini").unwrap();
    assert_eq!(model.model_id().name(), "gpt-5.4-mini");

    // Check the Host can move the future onto a task without polling it here.
    let options = InferenceOptions::default();
    let check: BoxFuture<'_, Result<ToolProbeOutcome, Error>> =
        Box::pin(model.probe_tools(&options, ProbeConsent::AllowCharge));
    drop(check);

    let _registry = RegistryClient::new().expect("default RegistryClient builds");

    let daemon_cfg = DaemonConfig::default();
    daemon_cfg
        .validate()
        .expect("default DaemonConfig validates");
    assert_eq!(DEFAULT_PORT, 8190);
    assert!(!current_build_id().is_empty());
}
