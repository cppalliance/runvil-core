//! A linked two-Pack Plugin exercised through the public SDK and fake Host.

#![cfg(feature = "test-support")]

use std::cell::{Cell, RefCell};
use std::task::Waker;

use runvil_plugin_sdk::testing::{self, Failure};
use runvil_plugin_sdk::{
    BoxFuture, Pack, PackInfo, Plugin, PluginHost, PluginRun, Refusal, RenderContext, ToolCall,
    ToolError, ToolInfo, ToolOutput,
};
use serde_json::json;

thread_local! {
    static EVENTS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static FAIL: Cell<&'static str> = const { Cell::new("") };
    static WAKE: RefCell<Option<Waker>> = const { RefCell::new(None) };
}

fn record(event: &'static str) -> usize {
    EVENTS.with_borrow_mut(|events| {
        events.push(event);
        events.iter().filter(|&&e| e == event).count()
    })
}

fn schemas() -> Vec<ToolInfo> {
    vec![ToolInfo::new(
        "who",
        "Identify this execution.",
        json!({"type":"object"}),
    )]
}

struct Shared;
struct Attached(usize);
struct Execution(usize, usize);
struct Instance(String);

impl Plugin for Shared {
    const NAME: &'static str = "shared";
    const VERSION: &'static str = "1";
    const PACKS: &'static [PackInfo] = &[
        PackInfo::new("acme/one").help("Execution identity"),
        PackInfo::new("acme/two"),
    ];

    fn load(_resources: &str) -> Result<Self, Refusal> {
        record("load");
        Ok(Self)
    }

    fn attach_host(&self, _resources: &str) -> Result<Option<Box<dyn PluginHost>>, Refusal> {
        match FAIL.get() {
            "attach" => Err(Refusal::new("attachment refused")),
            "panic attach" => panic!("attach failed"),
            _ => Ok(Some(Box::new(Attached(record("attach"))))),
        }
    }

    fn tools(&self, _: &str) -> Vec<ToolInfo> {
        schemas()
    }

    fn tool_help(&self, _: &str, _: &str) -> &'static str {
        "Returns Host and run IDs."
    }
}

impl PluginHost for Attached {
    fn begin_run(&self, _resources: &str) -> Result<Box<dyn PluginRun>, Refusal> {
        match FAIL.get() {
            "begin" => Err(Refusal::new("run refused")),
            "panic begin" => panic!("begin failed"),
            _ => Ok(Box::new(Execution(self.0, record("begin")))),
        }
    }
}

impl PluginRun for Execution {
    fn new_pack(&self, pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        match FAIL.get() {
            "pack" => Err(Refusal::new("Pack refused")),
            "panic pack" => panic!("factory failed"),
            _ => {
                record("new");
                Ok(Box::new(Instance(format!("{}:{}:{pack}", self.0, self.1))))
            }
        }
    }
}

impl Pack for Instance {
    fn tools(&self) -> Vec<ToolInfo> {
        schemas()
    }

    fn render(
        &self,
        cx: &RenderContext<'_>,
        mut offered: Vec<ToolInfo>,
    ) -> Result<Vec<ToolInfo>, Refusal> {
        record("render");
        if cx.model == r#"{"context":128}"# {
            offered[0].description = "Identify.".into();
        }
        Ok(offered)
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            if call.arguments() == "null" {
                let _pending = Pending;
                std::future::poll_fn(|cx| {
                    WAKE.replace(Some(cx.waker().clone()));
                    std::task::Poll::<()>::Pending
                })
                .await;
            }
            Ok(ToolOutput::trusted(&self.0))
        })
    }
}

struct Pending;

impl Drop for Pending {
    fn drop(&mut self) {
        record("cancel");
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        record("delete");
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        record("end");
        assert_ne!(FAIL.get(), "drop");
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        record("detach");
        assert_ne!(FAIL.get(), "drop");
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        WAKE.take();
        record("unload");
    }
}

#[test]
fn one_load_two_hosts_four_runs_eight_packs() {
    let loaded = testing::load::<Shared>().unwrap();
    let mut expected = vec!["load"];
    for host_id in 1..=2 {
        let host = loaded.attach_host().unwrap();
        expected.push("attach");
        let first = host.begin_run().unwrap();
        let second = host.begin_run().unwrap();
        expected.extend(["begin", "begin"]);
        for (offset, run) in [(1, first), (2, second)] {
            let one = run.new_pack("acme/one").unwrap();
            let two = run.new_pack("acme/two").unwrap();
            drop(run);
            let id = 2 * (host_id - 1) + offset;
            for (name, pack) in [("one", &one), ("two", &two)] {
                let reply = pack.call("who", "{}").unwrap().unwrap();
                assert_eq!(reply.text(), format!("{host_id}:{id}:acme/{name}"));
            }
            expected.extend(["new", "new", "delete", "delete", "end"]);
        }
        drop(host);
        expected.push("detach");
        EVENTS.with_borrow(|events| assert_eq!(*events, expected));
    }
    drop(loaded);
    expected.push("unload");
    assert_eq!(EVENTS.take(), expected);
}

#[test]
fn generic_help_precedes_attachment_and_survives_small_model_render() {
    let loaded = testing::load::<Shared>().unwrap();
    assert_eq!(loaded.pack_help("acme/one").unwrap(), "Execution identity");
    assert_eq!(loaded.pack_tools("acme/one").unwrap(), schemas());
    assert_eq!(
        loaded.tool_help("acme/one", "who").unwrap(),
        "Returns Host and run IDs."
    );
    assert_eq!(EVENTS.take(), ["load"]);
    let pack = loaded.new_pack("acme/one").unwrap();
    let shown = pack
        .render("0", r#"{"context":128}"#, pack.tools())
        .unwrap();
    assert_eq!(shown[0].description, "Identify.");
    assert_eq!(shown[0].input_schema, schemas()[0].input_schema);
    assert_eq!(loaded.pack_tools("acme/one").unwrap(), schemas());
    drop(pack);
    assert_eq!(
        EVENTS.take(),
        [
            "attach", "begin", "new", "render", "delete", "end", "detach"
        ]
    );
}

#[test]
fn cancellation_precedes_teardown_and_late_wake_is_valid_until_unload() {
    let loaded = testing::load::<Shared>().unwrap();
    let pack = loaded.new_pack("acme/one").unwrap();
    let other = loaded.attach_host().unwrap();
    let mut pending = pack.start("who", "null");
    assert_eq!(pending.step(), Ok(None));
    drop(other);
    drop(pending);
    drop(pack);
    WAKE.take().unwrap().wake();
    drop(loaded);
    assert_eq!(
        EVENTS.take(),
        [
            "load", "attach", "begin", "new", "attach", "detach", "cancel", "delete", "end",
            "detach", "unload"
        ]
    );
}

#[test]
fn failures_release_only_successful_scopes_and_contain_drop_panics() {
    let loaded = testing::load::<Shared>().unwrap();
    for (stage, reason) in [
        ("attach", "attachment refused"),
        ("panic attach", "attach failed"),
        ("begin", "run refused"),
        ("panic begin", "begin failed"),
        ("pack", "Pack refused"),
        ("panic pack", "factory failed"),
    ] {
        FAIL.set(stage);
        let Failure::Refused(message) = loaded.new_pack("acme/one").unwrap_err() else {
            panic!("expected a refusal for {stage}");
        };
        assert!(message.ends_with(reason), "{message}");
    }
    FAIL.set("drop");
    drop(loaded.new_pack("acme/one").unwrap());
    drop(loaded);
    assert_eq!(
        EVENTS.take(),
        [
            "load", "attach", "detach", "attach", "detach", "attach", "begin", "end", "detach",
            "attach", "begin", "end", "detach", "attach", "begin", "new", "delete", "end",
            "detach", "unload"
        ]
    );
}
