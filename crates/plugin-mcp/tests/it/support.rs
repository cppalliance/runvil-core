//! What the topics share: the Pack `install` inserts for a map of servers
//! on the test's runtime and the instances its factory makes, calls of its
//! two tools, waits on a server's status, and a server that never answers.

use std::sync::Arc;
use std::time::Duration;

use runvil_plugin::testing::TestCall;
use runvil_plugin::{Pack, PackDescriptor, PackFactory, PackRegistry};
use runvil_types::{Error, PackId, ToolCaller, ToolId, ToolOutput, ToolOutputTrust};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::fixture::Fixture;

/// A header value no reason, listing, or error may repeat.
pub(crate) const SECRET: &str = "ghp_secret_token_value_0042";

pub(crate) type Inserted = Result<Arc<dyn PackFactory>, Error>;

pub(crate) fn inserted(servers: Value) -> Vec<(PackDescriptor, PackId, Inserted)> {
    let mut packs = PackRegistry::new();
    plugin_mcp::install(&mut packs, servers, Handle::current())
        .expect("a fresh registry takes the Pack");
    packs.into_entries().collect()
}

pub(crate) fn factory(servers: Value) -> Inserted {
    let mut inserted = inserted(servers);
    let (_info, _id, factory) = inserted.pop().expect("install inserts one Pack");
    factory
}

pub(crate) fn instance(factory: &Arc<dyn PackFactory>) -> Arc<dyn Pack> {
    let id = PackId::parse("mcp").expect("a one-segment Pack id parses");
    factory.new_pack(&id).expect("the factory makes the Pack")
}

pub(crate) fn pack_over(servers: Value) -> Arc<dyn Pack> {
    let factory = factory(servers).expect("a server map inserts the Pack");
    instance(&factory)
}

pub(crate) fn remote(fixture: &Fixture, headers: &Value) -> Value {
    json!({ "url": fixture.url, "headers": headers })
}

/// Starts a [`Fixture`], installs a Pack with `"GitHub"` pointing at it,
/// waits for `"GitHub"` to become ready, and returns both.
pub(crate) async fn ready_github() -> (Fixture, Arc<dyn Pack>) {
    let fixture = Fixture::start().await;
    let pack = pack_over(json!({ "GitHub": remote(&fixture, &json!({})) }));
    ready(&pack, "GitHub").await;
    (fixture, pack)
}

fn tool_call(tool: &str) -> TestCall {
    TestCall::new(ToolId::parse(&format!("mcp/{tool}")).expect("a tool id parses"))
}

pub(crate) async fn invoke(pack: &Arc<dyn Pack>, tool: &str, args: Value) -> Result<String, Error> {
    let test = tool_call(tool).with_caller(ToolCaller::Model);
    let output = pack.call(test.context(), args).await?;
    assert_eq!(
        output.trust(),
        ToolOutputTrust::Untrusted,
        "output to a model round is untrusted"
    );
    Ok(output.text().to_owned())
}

pub(crate) async fn invoke_as_script(
    pack: &Arc<dyn Pack>,
    tool: &str,
    args: Value,
) -> Result<ToolOutput, Error> {
    pack.call(tool_call(tool).context(), args).await
}

pub(crate) async fn list(pack: &Arc<dyn Pack>, args: Value) -> Value {
    let text = invoke(pack, "get_dynamic_tools", args)
        .await
        .expect("the listing answers");
    serde_json::from_str(&text).expect("the listing is JSON")
}

pub(crate) async fn call(
    pack: &Arc<dyn Pack>,
    namespace: &str,
    tool: &str,
    arguments: Value,
) -> Result<String, Error> {
    invoke(
        pack,
        "call_dynamic_tool",
        json!({ "namespace": namespace, "toolName": tool, "arguments": arguments }),
    )
    .await
}

async fn wait_for(pack: &Arc<dyn Pack>, namespace: &str, done: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let entry = list(pack, json!({ "namespace": namespace })).await;
            if done(&entry) {
                return entry;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the server reaches the status long before this guard")
}

pub(crate) async fn settled(pack: &Arc<dyn Pack>, namespace: &str) -> Value {
    wait_for(pack, namespace, |entry| entry["status"] != "loading").await
}

pub(crate) async fn ready(pack: &Arc<dyn Pack>, namespace: &str) -> Value {
    wait_for(pack, namespace, |entry| entry["status"] == "ready").await
}

pub(crate) struct Silent {
    pub(crate) url: String,
    task: JoinHandle<()>,
}

impl Drop for Silent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Silent {
    pub(crate) async fn start() -> Silent {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let url = format!(
            "http://{}/mcp",
            listener.local_addr().expect("has an address")
        );
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        Silent { url, task }
    }
}
