//! Exercise final ownership across the SDK boundary and Tokio cancellation.

use std::sync::Mutex;
use std::thread::{self, ThreadId};
use std::time::Duration;

use runvil_plugin_sdk::{
    BoxFuture, Pack, PackInfo, Plugin, PluginHost, PluginRun, Refusal, ToolCall, ToolError,
    ToolInfo, ToolOutput,
};
use tokio::sync::oneshot;

use super::{Host, HostResources, PluginSet, retire};
use crate::runner::{ExecutionHost, HostDropMode, wait_for_release};

static RELEASES: Mutex<Vec<(&str, ThreadId)>> = Mutex::new(Vec::new());

struct Probe(&'static str);

impl Drop for Probe {
    fn drop(&mut self) {
        RELEASES
            .lock()
            .unwrap()
            .push((self.0, thread::current().id()));
    }
}

impl Plugin for Probe {
    const NAME: &'static str = "probe";
    const VERSION: &'static str = "1";
    const PACKS: &'static [PackInfo] = &[PackInfo::new("vendor/probe")];

    fn load(resources: &str) -> Result<Self, Refusal> {
        assert_eq!(resources, "{}");
        Ok(Self("unload"))
    }

    fn attach_host(&self, _: &str) -> Result<Option<Box<dyn PluginHost>>, Refusal> {
        Ok(Some(Box::new(Self("detach"))))
    }
}

impl PluginHost for Probe {
    fn begin_run(&self, _: &str) -> Result<Box<dyn PluginRun>, Refusal> {
        Ok(Box::new(Self("end")))
    }
}

impl PluginRun for Probe {
    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn Pack>, Refusal> {
        Ok(Box::new(Self("delete")))
    }
}

impl Pack for Probe {
    fn tools(&self) -> Vec<ToolInfo> {
        Vec::new()
    }

    fn call<'a>(&'a self, _: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        unreachable!()
    }
}

#[tokio::test]
async fn outstanding_pack_defers_ordered_teardown_until_final_release() {
    let worker = thread::current().id();
    let (set, _) = PluginSet::builder()
        .with_plugin(runvil_plugin_sdk::entry::<Probe>)
        .build();
    let mut run = set.attach().begin_run(HostResources::new());
    let pack = run.open_pack("probe", true).unwrap();
    wait_for_release(retire((run, set)).unwrap(), HostDropMode::WaitGracefully).await;
    assert!(RELEASES.lock().unwrap().is_empty());
    wait_for_release(retire(pack).unwrap(), HostDropMode::WaitGracefully).await;
    let events = RELEASES.lock().unwrap();
    assert_eq!(
        events.iter().map(|event| event.0).collect::<Vec<_>>(),
        ["delete", "end", "detach", "unload"]
    );
    assert!(events.iter().all(|event| event.1 != worker));
}

struct Signal(Option<oneshot::Sender<ThreadId>>);

impl Drop for Signal {
    fn drop(&mut self) {
        let _ = self.0.take().unwrap().send(thread::current().id());
    }
}

#[tokio::test]
async fn abort_detaches_final_host_release_from_async_worker() {
    let (tx, released) = oneshot::channel();
    let signal = Signal(Some(tx));
    let mut resources = HostResources::new();
    resources
        .provide("vendor/probe", move || {
            let _keep_alive = &signal;
            None
        })
        .unwrap();
    let (set, _) = PluginSet::builder().build();
    let host = Host::from_plugins(set).with_resources(resources).build();
    let (ready, started) = oneshot::channel();
    let job = tokio::spawn(async move {
        let _guard = ExecutionHost(Some(host));
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    started.await.unwrap();
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    let id = tokio::time::timeout(Duration::from_secs(5), released)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(id, thread::current().id());
}

#[tokio::test]
async fn bounded_wait_leaves_release_running() {
    let (tx, rx) = oneshot::channel();
    let (done, finished) = oneshot::channel();
    let task = tokio::task::spawn_blocking(move || {
        rx.blocking_recv().unwrap();
        done.send(()).unwrap();
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_release(task, HostDropMode::BoundedTimeout),
    )
    .await
    .unwrap();
    tx.send(()).unwrap();
    finished.await.unwrap();
}
