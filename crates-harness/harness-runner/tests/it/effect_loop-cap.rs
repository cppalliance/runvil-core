//! The tool-call cap: at most the setup's `max_tool_calls_in_flight` tool
//! calls run at once, the rest wait and start lowest effect id first, and
//! a waiting call that a withdrawal, a task cancel, or a run cancel
//! reaches is answered `Dropped` without ever starting.

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use harness_runner::recorder::{MemoryRecorder, RecordKind, RunId};
use harness_runner::{Harness, RunControl, RunSetup};
use runvil_context::InferenceResponse;
use runvil_engine::Prompt;
use runvil_plugin_sdk::{self as sdk, Pack, ToolInfo, ToolOutput};
use runvil_types::{BoxFuture, Error, ToolCall};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};

use super::FIRST_RUN;
use crate::scripted::{Kept, MODEL, ScriptedBroker, reply};
use crate::support::{Unused, assert_canceled, settle, until};

/// How long a test waits for a run before it fails.
const PATIENCE: Duration = Duration::from_secs(10);

/// The fixture tool every run here offers its model.
const TOOL: &str = "cap/park";

/// [`TOOL`]'s wire name, as the model calls it.
const WIRE: &str = "tests_cap_park";

/// The frontmatter every run here shares.
const FRONTMATTER: &str = "---\nname: runner-cap\ndescription: caps tool calls\nrunvil: 0\n\
    ---\n\n";

/// Main spawns Child and waits on a `wait` round while Child's loop asks
/// its round, then cancels Child and lingers on a second round.
const MAIN_CANCELS: &str = "## Main\n\n```lua\n\
    local t = tasks.spawn('../Child')\n\
    models.infer('wait')\n\
    tasks.cancel(t)\n\
    models.infer('linger')\n\
    return 'canceled'\n```\n\n";

/// Main spawns A, then B, and joins both.
const MAIN_JOINS: &str = "## Main\n\n```lua\n\
    local a = tasks.spawn('../A')\n\
    local b = tasks.spawn('../B')\n\
    tasks.join({ a, b })\n\
    return 'joined'\n```\n\n";

/// A section that offers [`TOOL`], runs a model loop over one user
/// message, `user`, and returns `result`.
fn looping(section: &str, user: &str, result: &str) -> String {
    format!(
        "## {section}\n\n```lua\ntools.offer('{TOOL}')\n\
         context:user('{user}')\nmodels.loop()\nreturn '{result}'\n```\n\n"
    )
}

/// Parses [`FRONTMATTER`] and `sections`.
fn prompt_of(sections: &str) -> Arc<Prompt> {
    let source = format!("{FRONTMATTER}{sections}");
    let prompt = Prompt::parse(&|_: &str| Ok(source.clone()), "prompt");
    Arc::new(prompt.expect("the cap fixture parses"))
}

/// Parks every call until the test adds a permit to `gate`, then answers
/// it. Logs each call's `name` argument as the call starts, on its first
/// poll, and counts each started call torn down before it answered.
#[derive(Clone)]
struct ParkingTool {
    gate: Arc<Semaphore>,
    started: Kept<String>,
    torn_down: Arc<AtomicUsize>,
}

impl ParkingTool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Arc::new(Semaphore::new(0)),
            started: Kept::default(),
            torn_down: Arc::default(),
        })
    }

    /// The `name` of every call started, in start order.
    fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }

    /// Lets `calls` more parked calls answer.
    fn open(&self, calls: usize) {
        self.gate.add_permits(calls);
    }

    fn torn_down(&self) -> usize {
        self.torn_down.load(Ordering::SeqCst)
    }
}

impl Pack for ParkingTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![
            ToolInfo::new(
                "park",
                "Park until the test opens the gate.",
                json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
            )
            .with_wire_name(WIRE),
        ]
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        let args: Value = serde_json::from_str(cx.arguments()).unwrap();
        let name = args["name"].as_str().unwrap_or_default().to_owned();
        let gate = Arc::clone(&self.gate);
        let started = Arc::clone(&self.started);
        let torn_down = Arc::clone(&self.torn_down);
        Box::pin(async move {
            started.lock().unwrap().push(name);
            let mut torn_down = TornDown(Some(torn_down));
            gate.acquire()
                .await
                .expect("the gate semaphore is never closed")
                .forget();
            torn_down.0 = None;
            Ok(ToolOutput::trusted("opened"))
        })
    }
}

/// Counts a call torn down before it answered.
struct TornDown(Option<Arc<AtomicUsize>>);

impl Drop for TornDown {
    fn drop(&mut self) {
        if let Some(count) = &self.0 {
            count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Plays each round through `script`, handed the round's last message.
fn answering(
    script: impl Fn(&str) -> BoxFuture<'static, Result<InferenceResponse, Error>>
    + Send
    + Sync
    + 'static,
) -> ScriptedBroker {
    ScriptedBroker::new(move |_round, messages| {
        let last = messages
            .last()
            .map(|message| message.content().to_owned())
            .unwrap_or_default();
        script(&last)
    })
}

/// A response asking for [`TOOL`] once per entry of `names`, each
/// call's id and `name` argument the entry.
fn parks(names: &[&str]) -> Result<InferenceResponse, Error> {
    let calls = names
        .iter()
        .map(|name| ToolCall::from_parts(*name, WIRE, json!({ "name": name })))
        .collect::<Result<Vec<_>, _>>()?;
    InferenceResponse::tool_calls(MODEL, calls)
}

/// One run's recorder, tool-call cap, and parking tool, shared by the
/// run and the test that steers it.
struct Rig {
    recorder: Arc<MemoryRecorder>,
    run_id: RunId,
    cap: NonZeroUsize,
    tool: Arc<ParkingTool>,
}

impl Rig {
    /// A rig whose run has at most `cap` tool calls in flight at once.
    fn with_cap(cap: usize) -> Self {
        Self {
            recorder: Arc::new(MemoryRecorder::new()),
            run_id: FIRST_RUN,
            cap: NonZeroUsize::new(cap).expect("the cap is not zero"),
            tool: ParkingTool::new(),
        }
    }

    /// Drives a run over `sections` under the rig's cap, with `broker` and
    /// the rig's tool, beside `steer`, and returns the run's result. Fails
    /// when the two outlast [`PATIENCE`].
    async fn drive<F>(
        &self,
        sections: &str,
        broker: ScriptedBroker,
        steer: impl FnOnce(RunControl) -> F,
    ) -> Result<String, Error>
    where
        F: Future<Output = ()>,
    {
        let host = crate::support::linked!(ParkingTool, (*self.tool).clone(), "tests/cap");
        let setup = RunSetup::new(self.recorder.clone(), Arc::new(broker), Arc::new(Unused))
            .max_tool_calls_in_flight(self.cap);
        let harness = Harness::new(host, prompt_of(sections), setup);
        let control = harness.control();
        let (report, ()) = tokio::time::timeout(PATIENCE, async {
            tokio::join!(harness.run(), steer(control))
        })
        .await
        .expect("the run ends in time");
        report.and_then(|r| r.result)
    }

    /// Whether the run has recorded a tool call whose `name` is `name`.
    fn recorded(&self, name: &str) -> bool {
        self.recorder.records(self.run_id).iter().any(|record| {
            record.kind == RecordKind::Effect && record.payload["ToolCall"]["args"]["name"] == name
        })
    }

    /// The answer payloads of the run's tool calls, in effect order.
    fn tool_call_answers(&self) -> Vec<Value> {
        let records = self.recorder.records(self.run_id);
        records
            .iter()
            .filter(|record| {
                record.kind == RecordKind::Effect && record.payload.get("ToolCall").is_some()
            })
            .map(|effect| {
                records
                    .iter()
                    .find(|record| {
                        record.kind == RecordKind::Answer && record.effect_id == effect.effect_id
                    })
                    .expect("every tool call is answered")
                    .payload
                    .clone()
            })
            .collect()
    }
}

#[tokio::test]
async fn the_cap_holds_extra_calls_until_one_lands() {
    let rig = Rig::with_cap(2);
    let broker = answering(|last| {
        let answer = if last == "go" {
            parks(&["c1", "c2", "c3"])
        } else {
            reply("done")
        };
        Box::pin(async move { answer })
    });

    let result = rig
        .drive(&looping("Only", "go", "done"), broker, |_control| async {
            until("two calls start", || rig.tool.started().len() >= 2).await;
            settle().await;
            assert_eq!(
                rig.tool.started(),
                ["c1", "c2"],
                "the third call waits for a slot"
            );
            rig.tool.open(1);
            until("the third call starts", || rig.tool.started().len() >= 3).await;
            rig.tool.open(2);
        })
        .await;

    assert_eq!(result, Ok("done".to_owned()));
    assert_eq!(rig.tool.started(), ["c1", "c2", "c3"]);
    assert_eq!(rig.tool_call_answers().len(), 3);
}

#[tokio::test]
async fn a_wide_batch_drains_in_issue_order_and_reuses_the_last_slot() {
    let rig = Rig::with_cap(1);
    let expected: Vec<_> = (0..256).map(|i| format!("call-{i}")).collect();
    let names = expected.clone();
    let broker = answering(move |last| {
        let answer = if last == "go" {
            parks(&names.iter().map(String::as_str).collect::<Vec<_>>())
        } else {
            reply("done")
        };
        Box::pin(async move { answer })
    });
    let tool = &rig.tool;
    let result = rig
        .drive(&looping("Only", "go", "done"), broker, |_| async {
            until("the last call is queued", || rig.recorded("call-255")).await;
            until("the first call starts", || !tool.started().is_empty()).await;
            assert_eq!(tool.started(), ["call-0"]);
            tool.open(expected.len());
        })
        .await;
    assert_eq!(result, Ok("done".to_owned()));
    assert_eq!(tool.started(), expected);
    assert_eq!(tool.torn_down(), 0);
}

#[tokio::test]
async fn waiting_calls_start_oldest_first() {
    let rig = Rig::with_cap(1);
    let tool = Arc::clone(&rig.tool);
    let broker = answering(move |last| match last {
        "a" => Box::pin(async { parks(&["a1", "a2", "a3"]) }),
        "b" => {
            let tool = Arc::clone(&tool);
            Box::pin(async move {
                until("a1 starts", || tool.started().contains(&"a1".to_owned())).await;
                parks(&["b1"])
            })
        }
        _ => Box::pin(async { reply("done") }),
    });
    let sections = format!(
        "{MAIN_JOINS}{}{}",
        looping("A", "a", "a done"),
        looping("B", "b", "b done")
    );

    let result = rig
        .drive(&sections, broker, |_control| async {
            until("B's call is issued", || rig.recorded("b1")).await;
            settle().await;
            assert_eq!(rig.tool.started(), ["a1"], "the cap holds the rest");
            rig.tool.open(4);
        })
        .await;

    assert_eq!(result, Ok("joined".to_owned()));
    assert_eq!(
        rig.tool.started(),
        ["a1", "a2", "a3", "b1"],
        "A's waiting calls start before B's newer one"
    );
}

#[tokio::test]
async fn a_call_withdrawn_in_the_step_that_issued_it_never_starts() {
    let rig = Rig::with_cap(2);
    let child_answered = Arc::new(Notify::new());
    let broker = answering(move |last| {
        let child_answered = Arc::clone(&child_answered);
        match last {
            "go" => Box::pin(async move {
                let answer = parks(&["c1", "c2"]);
                child_answered.notify_one();
                answer
            }),
            "wait" => Box::pin(async move {
                child_answered.notified().await;
                reply("go")
            }),
            _ => Box::pin(async { reply("done") }),
        }
    });
    let sections = format!("{MAIN_CANCELS}{}", looping("Child", "go", "child done"));

    let result = rig.drive(&sections, broker, |_control| async {}).await;

    assert_eq!(result, Ok("canceled".to_owned()));
    assert!(
        rig.tool.started().is_empty(),
        "a withdrawn call never starts: {:?}",
        rig.tool.started()
    );
    assert_eq!(
        rig.tool_call_answers(),
        [json!("Dropped"), json!("Dropped")]
    );
}

#[tokio::test]
async fn canceling_a_task_drops_its_waiting_and_running_calls() {
    let rig = Rig::with_cap(1);
    let tool = Arc::clone(&rig.tool);
    let broker = answering(move |last| match last {
        "go" => Box::pin(async { parks(&["c1", "c2"]) }),
        "wait" => {
            let tool = Arc::clone(&tool);
            Box::pin(async move {
                until("one of Child's calls starts", || !tool.started().is_empty()).await;
                reply("go")
            })
        }
        _ => Box::pin(async { reply("done") }),
    });
    let sections = format!("{MAIN_CANCELS}{}", looping("Child", "go", "child done"));

    let result = rig.drive(&sections, broker, |_control| async {}).await;

    assert_eq!(result, Ok("canceled".to_owned()));
    assert_eq!(rig.tool.started(), ["c1"], "the waiting call never started");
    assert_eq!(rig.tool.torn_down(), 1, "the running call was torn down");
    assert_eq!(
        rig.tool_call_answers(),
        [json!("Dropped"), json!("Dropped")]
    );
}

#[tokio::test]
async fn a_cancel_drops_waiting_calls_without_starting_them() {
    let rig = Rig::with_cap(1);
    let broker = answering(|last| {
        let answer = if last == "go" {
            parks(&["c1", "c2"])
        } else {
            reply("done")
        };
        Box::pin(async move { answer })
    });

    let tool = &rig.tool;
    let result = rig
        .drive(
            &looping("Only", "go", "done"),
            broker,
            |control| async move {
                until("one call starts", || !tool.started().is_empty()).await;
                control.cancel();
            },
        )
        .await;

    assert_canceled(&result);
    assert_eq!(rig.tool.started(), ["c1"], "the waiting call never started");
    assert_eq!(
        rig.tool_call_answers(),
        [json!("Dropped"), json!("Dropped")]
    );
}
