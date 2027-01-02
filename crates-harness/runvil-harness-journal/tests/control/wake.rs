use std::cell::Cell;
use std::future::poll_fn;
use std::pin::pin;
use std::sync::OnceLock;
use std::task::{Context, Poll, Waker};

use runvil_harness::vfs::VfsRef;
use runvil_harness::{RunControl, RunSetup};
use runvil_plugin_sdk as sdk;
use serde_json::json;

use super::{
    Arc, AtomicUsize, BoxFuture, Duration, Error, Event, FindTextPrompt, ForkPoint, Gate, Harness,
    Host, Journal, Launch, Ordering, Path, Record, RecordKind, RecordObserver, RunId, TestResult,
    timeout,
};

const BATCH: &[&str] = &["same", "pending", "same"];

enum Wake {
    Read,
    Send(OnceLock<Waker>),
    Deferred,
}

struct Probe {
    wake: Wake,
    control: OnceLock<RunControl>,
    calls: AtomicUsize,
    renders: AtomicUsize,
    operations: AtomicUsize,
}

impl RecordObserver for Probe {
    fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
        if replayed || record.kind != RecordKind::Effect {
            return;
        }
        let Some(control) = self.control.get() else {
            panic!("missing run control")
        };
        if record.payload.get("Render").is_some() {
            assert!(control.send("msg".into()));
        } else if record.payload.get("Chat").is_some() {
            control.cancel();
        }
    }
}

thread_local! {
    static LOAD: Cell<Option<Arc<Probe>>> = const { Cell::new(None) };
}

struct Tool(Arc<Probe>);

impl sdk::Plugin for Tool {
    const NAME: &'static str = "probe";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("tests/probe")];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        LOAD.take()
            .map(Self)
            .ok_or_else(|| sdk::Refusal::new("missing probe"))
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(Self(self.0.clone())))
    }
}

impl sdk::Pack for Tool {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![sdk::ToolInfo::new(
            "read",
            "Read one byte.",
            json!({"type":"object","properties":{}}),
        )]
    }

    fn render(
        &self,
        _: &sdk::RenderContext<'_>,
        offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        self.0.renders.fetch_add(1, Ordering::SeqCst);
        Ok(offered)
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let Some(control) = self.0.control.get() else {
                panic!("missing run control")
            };
            match &self.0.wake {
                Wake::Read => {
                    // Ask on the same poll that raises cancellation.
                    control.cancel();
                    let _ = cx.read_range("/missing", 0, 1).await;
                    panic!("the canceled read returned to the Pack")
                }
                Wake::Send(waker) => {
                    poll_fn(|task| {
                        if waker.set(task.waker().clone()).is_err() {
                            control.cancel();
                        }
                        Poll::Pending
                    })
                    .await
                }
                Wake::Deferred => panic!("the canceled Chat invoked the tool"),
            }
        })
    }
}

fn dropped(record: &Record, id: u64) {
    assert_eq!(record.kind, RecordKind::Answer);
    assert_eq!(record.effect_id, Some(id));
    assert_eq!(record.payload, "Dropped");
}

async fn exercise(wake: Wake, delivered: &[&str]) -> TestResult<()> {
    let deferred = matches!(wake, Wake::Deferred);
    let script = if deferred {
        "tools.offer('probe/read')\ncontext:user('hi')\nreturn models.loop()"
    } else {
        "return tools.call('probe/read')"
    };
    let source = format!(
        "---\nname: wake\ndescription: wake\nrunvil: 0\nuses: [tests/probe, user]\n---\n\n\
         ## Only\n\n```lua\n{script}\n```\n"
    );
    let probe = Arc::new(Probe {
        wake,
        control: OnceLock::new(),
        calls: AtomicUsize::new(0),
        renders: AtomicUsize::new(0),
        operations: AtomicUsize::new(0),
    });
    LOAD.set(Some(probe.clone()));
    let host = Host::builder(FindTextPrompt::new("wake.md", source))
        .with_plugin(sdk::entry::<Tool>)
        .build();
    let prompt = host.parse("wake.md")?;
    let build = |setup: RunSetup| {
        let counter = probe.clone();
        let files = VfsRef::builder()
            .mount("/", VfsRef::default())
            .on_op(move |_| {
                counter.operations.fetch_add(1, Ordering::SeqCst);
            })
            .build();
        Harness::new(
            host.clone(),
            prompt.clone(),
            setup.has_user(true).vfs(files),
        )
    };
    let journal = Journal::open(Path::new(":memory:"))?;
    let session = journal.start(Launch {
        prompt: "wake.md".into(),
        args: "{}".into(),
        model: None,
    });
    let gate = Arc::new(Gate::new()?);
    let mut setup = session.setup(gate.clone(), gate.clone());
    if deferred {
        setup = setup.observe(probe.clone());
    }
    let run = build(setup);
    let control = probe.control.get_or_init(|| run.control());
    for &text in delivered {
        assert!(control.send(text.into()));
    }
    let mut driver = pin!(run.run());
    if let Wake::Send(waker) = &probe.wake {
        // Park the tool, then make the send and tool ready together. The
        // driver takes the batch before polling the tool in its answer drain.
        let mut cx = Context::from_waker(Waker::noop());
        assert!(driver.as_mut().poll(&mut cx).is_pending());
        for &text in BATCH {
            assert!(control.send(text.into()));
        }
        waker.get().ok_or("tool did not park")?.wake_by_ref();
    }
    let report = timeout(Duration::from_secs(5), driver).await??;
    assert!(report.result.as_ref().is_err_and(Error::is_canceled));
    let check_dispatch = || {
        assert_eq!(probe.calls.load(Ordering::SeqCst), usize::from(!deferred));
        assert_eq!(probe.renders.load(Ordering::SeqCst), usize::from(deferred));
        assert_eq!(probe.operations.load(Ordering::SeqCst), 0);
        assert_eq!(gate.calls.load(Ordering::SeqCst), 0);
    };
    check_dispatch();
    let rows = journal.stored_records(report.run_id)?;
    let saved = journal.manifest(report.run_id)?.ok_or("missing manifest")?;
    let effect = |name: &str| {
        rows.iter()
            .position(|r| {
                r.record.kind == RecordKind::Effect && r.record.payload.get(name).is_some()
            })
            .ok_or_else(|| format!("missing {name} effect"))
    };
    let (issued, phase, checks) = if deferred {
        (effect("Chat")?, "after_step", 0)
    } else {
        let tool = effect("ToolCall")?;
        assert_eq!(tool + 1, 4 + delivered.len());
        (tool, "before_step", 1)
    };
    let after = issued + 1;
    assert_eq!(saved["cancel"]["after"], after);
    assert_eq!(saved["cancel"]["checks_done"], checks);
    assert_eq!(saved["cancel"]["at"], phase);
    assert_eq!(saved["unread"], json!(report.unread));
    let parent = rows[issued].record.effect_id.ok_or("missing effect ID")?;
    let expected = match probe.wake {
        Wake::Read => {
            assert!(report.unread.is_empty());
            assert_eq!(rows.len(), 10);
            assert!(
                rows[4..7]
                    .iter()
                    .all(|r| r.record.kind == RecordKind::Event)
            );
            assert_eq!(rows[6].record.payload["kind"], "run_failed");
            let file = &rows[7].record;
            assert_eq!(file.kind, RecordKind::Effect);
            assert_eq!(file.payload["Vfs"]["call"], parent);
            assert_eq!(
                file.payload["Vfs"]["op"]["ReadRange"],
                json!({"path":"/missing","offset":0,"len":1})
            );
            let child = file.effect_id.ok_or("missing read ID")?;
            assert_ne!(child, parent);
            dropped(&rows[8].record, child);
            dropped(&rows[9].record, parent);
            json!({"kind":"file","parent":parent,"child":child})
        }
        Wake::Send(_) => {
            assert_eq!(report.unread, [delivered, BATCH].concat());
            let inbox: Vec<_> = rows
                .iter()
                .filter(|r| r.record.payload["kind"] == "inbox_message")
                .map(|r| &r.record.payload["text"])
                .collect();
            assert_eq!(json!(inbox), json!(delivered));
            dropped(&rows[after].record, parent);
            assert!(
                rows[after + 1..]
                    .iter()
                    .all(|r| r.record.kind == RecordKind::Event)
            );
            json!({"kind":"send","released_after":after,"check":1,"texts":BATCH})
        }
        Wake::Deferred => {
            // The root Render answer defers delivery until Chat has been issued.
            let render = effect("Render")?;
            let answer = &rows[render + 1].record;
            assert!(render + 1 < issued);
            assert_eq!(answer.kind, RecordKind::Answer);
            assert_eq!(answer.effect_id, rows[render].record.effect_id);
            assert!(answer.payload.get("Render").is_some());
            dropped(&rows[after].record, parent);
            assert_eq!(report.unread, ["msg"]);
            assert!(
                rows.iter()
                    .all(|r| r.record.payload["kind"] != "inbox_message")
            );
            json!({"kind":"send","released_after":render + 1,"check":1,"texts":["msg"]})
        }
    };

    // Replay twice unchanged, then add fresh input to a separate child.
    let mut parent = report.run_id;
    for fresh in [&[][..], &[], &["same", "fresh"]] {
        let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None)?;
        let child = build(fork.setup_offline(Error::unavailable(), gate.clone()));
        let mut unread = report.unread.clone();
        for &text in fresh {
            assert!(child.control().send(text.into()));
            unread.push(text.to_owned());
        }
        let replay = timeout(Duration::from_secs(5), child.run()).await??;
        assert_eq!(replay.result, report.result);
        assert_eq!(replay.unread, unread);
        assert_eq!(journal.stored_records(replay.run_id)?, rows);
        let copy = journal.manifest(replay.run_id)?.ok_or("missing replay")?;
        assert_eq!(copy["cancel"], saved["cancel"]);
        assert_eq!(copy["unread"], json!(unread));
        check_dispatch();
        parent = replay.run_id;
    }
    assert_eq!(saved["cancel"]["wake"], expected);
    Ok(())
}

#[tokio::test]
async fn cancel_wake_drops_the_nested_read_and_its_parent_after_teardown() -> TestResult<()> {
    exercise(Wake::Read, &[]).await
}

#[tokio::test]
async fn cancel_wake_keeps_the_dequeued_send_unread_without_an_answer() -> TestResult<()> {
    exercise(Wake::Send(OnceLock::new()), &[]).await?;
    exercise(Wake::Send(OnceLock::new()), &["earlier", "same"]).await
}

#[tokio::test]
async fn cancel_wake_deferred_by_root_render_drops_chat_before_dispatch() -> TestResult<()> {
    exercise(Wake::Deferred, &[]).await
}
