//! The main chain's inbox through `RunControl::send`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use harness_runner::recorder::{MemoryRecorder, Record, RecordKind};
use runvil_engine::ErrorCode;
use serde_json::json;
use tokio::sync::Notify;

use super::{
    FIRST_RUN, answers_to, bare_host, hooked_recorder, is_event, is_store_write, launch,
    lua_prompt, main_waits, plain_harness, prompt_using, run_beside, settle, setup, until,
};
use crate::scripted::{Held, ScriptedBroker, calls_hold_once, held_broker, hold_host, reply};
use crate::support::{FailingRecorder, assert_canceled};

fn messages(records: &[Record]) -> Vec<String> {
    records
        .iter()
        .filter(|record| is_event(record, "inbox_message"))
        .filter_map(|record| record.payload["text"].as_str().map(str::to_owned))
        .collect()
}

#[track_caller]
fn position(records: &[Record], what: &str, wanted: impl Fn(&Record) -> bool) -> usize {
    records
        .iter()
        .position(wanted)
        .unwrap_or_else(|| panic!("the record holds {what}: {records:?}"))
}

fn gated_broker(gate: &Arc<Notify>) -> ScriptedBroker {
    let gate = Arc::clone(gate);
    let calls = AtomicUsize::new(0);
    ScriptedBroker::new(move |_round, messages| {
        if calls.fetch_add(1, Ordering::SeqCst) > 0 {
            let asked = messages
                .last()
                .map(|message| message.content().to_owned())
                .unwrap_or_default();
            return Box::pin(async move { reply(format!("re: {asked}")) });
        }
        let gate = Arc::clone(&gate);
        Box::pin(async move {
            gate.notified().await;
            reply("first")
        })
    })
}

#[tokio::test]
async fn sends_before_start_and_while_waiting_deliver_in_order_and_closed_runs_refuse_sends() {
    let receives = lua_prompt("return 'got ' .. tasks.receive()");
    let receives_twice = lua_prompt(
        "local first = tasks.receive()\n\
         local second = tasks.receive()\n\
         return first .. '|' .. second",
    );

    // 1. Send while waiting on inbox resumes the run
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = plain_harness(&recorder, ScriptedBroker::replying(), &receives_twice);
    let watched = Arc::clone(&recorder);
    let report = run_beside(harness, |control| async move {
        until("the main chain waits on its inbox", || {
            main_waits(&watched.records(FIRST_RUN)) == 1
        })
        .await;
        assert!(control.send("one".to_owned()));
        until("the main chain waits on its inbox again", || {
            main_waits(&watched.records(FIRST_RUN)) == 2
        })
        .await;
        assert!(control.send("two".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("one|two".to_owned()));
    assert!(report.unread.is_empty());

    // 2. Send before run starts is delivered before first step, and post-end send returns false
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = plain_harness(&recorder, ScriptedBroker::replying(), &receives);
    let control = harness.control();
    assert!(control.send("early".to_owned()));
    let report = harness.run().await.expect("the run is reported");
    assert_eq!(report.result, Ok("got early".to_owned()));
    assert!(!control.send("late".to_owned()));
    assert!(report.unread.is_empty());
    let records = recorder.records(report.run_id);
    assert!(is_event(&records[0], "inbox_message") && records[0].payload["text"] == "early");
    assert!(is_event(&records[1], "run_started"));
    assert_eq!(main_waits(&records), 0);
    assert_eq!(messages(&records), ["early"]);

    // 3. Send returns false after recorder refusal, Harness drop, or unpolled `run()` drop
    let failing = launch(
        bare_host(),
        &receives,
        setup(
            Arc::new(FailingRecorder::failing_on(2)),
            ScriptedBroker::replying(),
        ),
    );
    let failing_ctrl = failing.control();
    let refusal = failing.run().await.expect_err("recorder refused");
    assert_eq!(refusal.code, ErrorCode::RecorderFailed);
    assert!(!failing_ctrl.send("late".to_owned()));

    let dropped_harness = plain_harness(&recorder, ScriptedBroker::replying(), &receives);
    let dropped_ctrl = dropped_harness.control();
    drop(dropped_harness);
    assert!(!dropped_ctrl.send("late".to_owned()));

    let unpolled = plain_harness(&recorder, ScriptedBroker::replying(), &receives);
    let unpolled_ctrl = unpolled.control();
    drop(unpolled.run());
    assert!(!unpolled_ctrl.send("late".to_owned()));

    // 4. Pre-start canceled run reports queued sends as unread
    let recorder = Arc::new(MemoryRecorder::new());
    let canceled_harness = plain_harness(&recorder, ScriptedBroker::replying(), &receives);
    let canceled_ctrl = canceled_harness.control();
    canceled_ctrl.cancel();
    for text in ["one", "two"] {
        assert!(canceled_ctrl.send(text.to_owned()));
    }
    let report = canceled_harness.run().await.expect("reported");
    assert_canceled(&report.result);
    assert_eq!(report.unread, ["one", "two"]);
    assert!(recorder.records(report.run_id).is_empty());
    assert!(!canceled_ctrl.send("late".to_owned()));
}

#[tokio::test]
async fn the_recorder_holds_a_sent_messages_event_ahead_of_the_records_of_the_step_that_applies_it()
{
    let receives_writes = lua_prompt(
        "local text = tasks.receive()\n\
         log('read')\n\
         store.write('note.md', text)\n\
         return text",
    );
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = plain_harness(&recorder, ScriptedBroker::replying(), &receives_writes);
    let watched = Arc::clone(&recorder);

    let report = run_beside(harness, |control| async move {
        until("the main chain waits on its inbox", || {
            main_waits(&watched.records(FIRST_RUN)) == 1
        })
        .await;
        assert!(control.send("hello".to_owned()));
    })
    .await
    .expect("the run is reported");

    assert_eq!(report.result, Ok("hello".to_owned()));
    let records = recorder.records(report.run_id);
    let waited = position(&records, "the wait", |r| is_event(r, "inbox_waiting"));
    let sent = position(&records, "the message", |r| is_event(r, "inbox_message"));
    let logged = position(&records, "the read's log", |r| is_event(r, "lua"));
    let written = position(&records, "the write", |r| r.kind == RecordKind::Effect);
    assert_eq!(sent, waited + 1);
    assert!(sent < logged && logged < written);
    let message = &records[sent];
    assert_eq!(message.task_id, "0");
    assert_eq!(message.payload["text"], json!("hello"));
    assert!(message.task_seq < records[logged].task_seq);
}

#[tokio::test]
async fn a_cancel_while_the_run_waits_for_input_ends_it_canceled() {
    let receives = lua_prompt("return 'got ' .. tasks.receive()");
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = plain_harness(&recorder, ScriptedBroker::replying(), &receives);
    let watched = Arc::clone(&recorder);

    let report = run_beside(harness, |control| async move {
        until("the main chain waits on its inbox", || {
            main_waits(&watched.records(FIRST_RUN)) == 1
        })
        .await;
        settle().await;
        assert_eq!(watched.result(FIRST_RUN), None);
        control.cancel();
    })
    .await
    .expect("the run is reported");

    assert_canceled(&report.result);
    assert_eq!(recorder.result(report.run_id), Some(report.result.clone()));
    assert!(report.unread.is_empty());
}

#[tokio::test]
async fn stops_preserve_messages_sent_before_after_or_during_record_hooks() {
    let loops_then_receives = prompt_using(
        &["tests/harness"],
        &[(
            "Only",
            "tools.offer('harness/hold')\n\
             messages:user('hold')\n\
             local ok, err = pcall(models.loop)\n\
             return tostring(ok) .. ':' .. err.kind .. '|' .. tasks.receive()",
        )],
    );

    // 1. Stop during tool call leaves message sent before it queued for next receive
    let tool = Arc::new(Held::default());
    let broker = calls_hold_once();
    let rounds = broker.rounds();
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        hold_host(&tool),
        &loops_then_receives,
        setup(recorder.clone(), broker),
    );
    let (watched, delivered) = (Arc::clone(&tool), Arc::clone(&recorder));
    let report = run_beside(harness, |control| async move {
        until("the model's tool call is in flight", || {
            watched.started() == 1
        })
        .await;
        assert!(control.send("queued".to_owned()));
        until("the loop delivers the message", || {
            messages(&delivered.records(FIRST_RUN)) == ["queued"]
        })
        .await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("false:canceled|queued".to_owned()));
    assert_eq!(tool.dropped(), 1);
    assert_eq!(rounds.lock().unwrap().len(), 1);
    assert_eq!(
        answers_to(&recorder.records(report.run_id), "ToolCall"),
        [json!("Dropped")]
    );

    // 2. Stop then send while round is in flight
    let chat = Arc::new(Held::default());
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        hold_host(&Arc::default()),
        &loops_then_receives,
        setup(recorder.clone(), held_broker(&chat)),
    );
    let watched = Arc::clone(&chat);
    let report = run_beside(harness, |control| async move {
        until("the model round is in flight", || watched.started() == 1).await;
        control.stop_round();
        assert!(control.send("after".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("false:canceled|after".to_owned()));
    assert_eq!((chat.started(), chat.dropped()), (1, 1));
    assert_eq!(
        answers_to(&recorder.records(report.run_id), "Chat"),
        [json!("Dropped")]
    );

    // 3. Stop and send raised as the loop records a message
    let loops_twice = lua_prompt(
        "messages:user('hold')\n\
         local ok, err = pcall(models.loop)\n\
         local first = tasks.receive()\n\
         local second = tasks.receive()\n\
         return tostring(ok) .. ':' .. err.kind .. '|' .. first .. '|' .. second",
    );
    let chat = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if is_event(record, "inbox_message") && record.payload["text"] == "A" {
            control.stop_round();
            assert!(control.send("B".to_owned()));
        }
    });
    let harness = launch(
        bare_host(),
        &loops_twice,
        setup(recorder, held_broker(&chat)),
    );
    slot.set(harness.control()).unwrap();
    let watched = Arc::clone(&chat);
    let report = run_beside(harness, |control| async move {
        until("the model round is in flight", || watched.started() == 1).await;
        assert!(control.send("A".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("false:canceled|A|B".to_owned()));
    assert_eq!((chat.started(), chat.dropped()), (1, 1));
}

#[tokio::test]
async fn a_stop_first_seen_right_after_reissuing_a_round_drops_reissue_and_starts_other_tasks() {
    let steers_child = prompt_using(
        &[],
        &[
            (
                "Main",
                "local child = tasks.spawn('../Child')\n\
                 tasks.send(child, (tasks.receive()))\n\
                 local _t, _ok, report = tasks.join_any({ child })\n\
                 return report",
            ),
            (
                "Child",
                "messages:user('hold')\n\
                 local ok, err = pcall(models.loop)\n\
                 return tostring(ok) .. ':' .. err.kind",
            ),
        ],
    );
    let chat = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if is_event(record, "inbox_message") && record.task_id == "0.0" {
            control.stop_round();
        }
    });
    let harness = launch(
        bare_host(),
        &steers_child,
        setup(recorder, held_broker(&chat)),
    );
    slot.set(harness.control()).unwrap();
    let watched = Arc::clone(&chat);
    let report = run_beside(harness, |control| async move {
        until("the child's round is in flight", || watched.started() == 1).await;
        assert!(control.send("steer".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("false:canceled".to_owned()));
    assert_eq!((chat.started(), chat.dropped()), (1, 1));
    assert_eq!(
        answers_to(&records.records(report.run_id), "Chat"),
        [json!("Dropped"), json!("Dropped")]
    );

    // Same step also issues Main's own round, which still starts and completes:
    let steers_then_loops = prompt_using(
        &[],
        &[
            (
                "Main",
                "local child = tasks.spawn('../Child')\n\
                 tasks.send(child, (tasks.receive()))\n\
                 messages:user('mine')\n\
                 models.loop()\n\
                 local _t, _ok, report = tasks.join_any({ child })\n\
                 return messages[#messages].content .. '|' .. report",
            ),
            (
                "Child",
                "messages:user('hold')\n\
                 local ok, err = pcall(models.loop)\n\
                 return tostring(ok) .. ':' .. err.kind",
            ),
        ],
    );
    let gate = Arc::new(Notify::new());
    let broker = gated_broker(&gate);
    let rounds = broker.rounds();
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if is_event(record, "inbox_message") && record.task_id == "0.0" {
            control.stop_round();
        }
    });
    let harness = launch(bare_host(), &steers_then_loops, setup(recorder, broker));
    slot.set(harness.control()).unwrap();
    let watched = Arc::clone(&rounds);
    let report = run_beside(harness, |control| async move {
        until("the child's round is in flight", || {
            watched.lock().unwrap().len() == 1
        })
        .await;
        assert!(control.send("steer".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("re: mine|false:canceled".to_owned()));
    assert_eq!(rounds.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn sends_during_streaming_or_as_final_reply_lands_steer_and_record_in_order() {
    let loops =
        lua_prompt("messages:user('hi')\nmodels.loop()\nreturn messages[#messages].content");

    // 1. Send while held round streams aborts it and reissues with message
    let chat = Arc::new(Held::default());
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        &loops,
        setup(recorder.clone(), held_broker(&chat)),
    );
    let watched = Arc::clone(&chat);
    let report = run_beside(harness, |control| async move {
        until("the model round is in flight", || watched.started() == 1).await;
        assert!(control.send("steer".to_owned()));
        until("the loop asks again", || watched.started() == 2).await;
        assert_eq!(watched.dropped(), 1);
        control.cancel();
    })
    .await
    .expect("the run is reported");
    assert_canceled(&report.result);
    let records = recorder.records(report.run_id);
    assert_eq!(
        answers_to(&records, "Chat").first(),
        Some(&json!("Dropped"))
    );
    let requests: Vec<_> = records
        .iter()
        .filter(|r| r.kind == RecordKind::Effect)
        .filter_map(|r| r.payload.get("Chat"))
        .collect();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["messages"]
        .as_array()
        .and_then(|m| m.last())
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default();
    assert!(last.ends_with("This message arrived while you were working:\n\nsteer"));

    // 2. Send once a round's answer has landed keeps that answer, records InboxMessage after
    //    AssistantReply, and asks again with the message
    let gate = Arc::new(Notify::new());
    let broker = gated_broker(&gate);
    let rounds = broker.rounds();
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = plain_harness(&recorder, broker, &loops);
    let report = run_beside(harness, |control| async move {
        until("the model round is in flight", || {
            rounds.lock().unwrap().len() == 1
        })
        .await;
        gate.notify_one();
        assert!(control.send("more".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(
        report.result,
        Ok("re: This message arrived while you were working:\n\nmore".to_owned())
    );
    assert!(report.unread.is_empty());
    let records = recorder.records(report.run_id);
    let chats = answers_to(&records, "Chat");
    assert_eq!(chats.len(), 2);
    assert_eq!(chats[0]["Chat"]["Ok"]["reply"], "first");
    let replied = position(&records, "the first reply", |r| {
        is_event(r, "assistant_reply") && r.payload["text"] == "first"
    });
    let sent = position(&records, "the message", |r| is_event(r, "inbox_message"));
    assert!(replied < sent);
    let seqs: Vec<u32> = records
        .iter()
        .filter(|r| r.kind == RecordKind::Event && r.task_id == "0")
        .map(|r| r.task_seq)
        .collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
}

#[tokio::test]
async fn a_run_that_ends_with_messages_it_never_read_reports_them_unread_oldest_first() {
    let receives_writes = lua_prompt(
        "local text = tasks.receive()\n\
         log('read')\n\
         store.write('note.md', text)\n\
         return text",
    );
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if is_store_write(record) {
            assert!(control.send("three".to_owned()));
        }
    });
    let harness = launch(
        bare_host(),
        &receives_writes,
        setup(recorder, ScriptedBroker::replying()),
    );
    let control = harness.control();
    slot.set(control.clone()).unwrap();
    for text in ["one", "two"] {
        assert!(control.send(text.to_owned()));
    }

    let report = harness.run().await.expect("the run is reported");
    assert_eq!(report.result, Ok("one".to_owned()));
    assert_eq!(report.unread, ["two", "three"]);
    assert_eq!(messages(&records.records(report.run_id)), ["one", "two"]);
}

struct GatedRenderPack {
    id: runvil_plugin::PackId,
    gate: Arc<Notify>,
    entered: Arc<Notify>,
}

impl runvil_plugin::Pack for GatedRenderPack {
    fn tools(&self) -> Vec<runvil_plugin::ToolInfo> {
        let tool_id = runvil_plugin::ToolId::parse(&format!("{}/ping", self.id)).unwrap();
        vec![tool_id.into_tool_info("ping", json!({"type": "object"}))]
    }

    fn render<'a>(
        &'a self,
        _cx: runvil_plugin::RenderContext<'a>,
        offered: Vec<runvil_plugin::ToolInfo>,
    ) -> runvil_engine::BoxFuture<'a, Result<Vec<runvil_plugin::ToolInfo>, runvil_engine::Error>>
    {
        let gate = Arc::clone(&self.gate);
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_one();
            gate.notified().await;
            Ok(offered)
        })
    }

    fn call<'a>(
        &'a self,
        _cx: runvil_plugin::ToolContext<'a>,
        _args: serde_json::Value,
    ) -> runvil_engine::BoxFuture<'a, Result<runvil_plugin::ToolOutput, runvil_engine::Error>> {
        Box::pin(async { Ok(runvil_plugin::ToolOutput::trusted("ok")) })
    }
}

fn gated_render_host(gate: &Arc<Notify>, entered: &Arc<Notify>) -> Arc<harness_runner::Host> {
    let gate = Arc::clone(gate);
    let entered = Arc::clone(entered);
    harness_runner::Host::builder(harness_runner::FindTextPrompt::new("unused", ""))
        .with_rust_plugin(move |packs| {
            packs.insert(
                runvil_plugin::PackInfo::new("tests/render"),
                move |id: &runvil_plugin::PackId| {
                    Ok(Arc::new(GatedRenderPack {
                        id: id.clone(),
                        gate: Arc::clone(&gate),
                        entered: Arc::clone(&entered),
                    }) as Arc<dyn runvil_plugin::Pack>)
                },
            )
        })
        .build()
}

#[tokio::test]
async fn a_stop_after_same_step_chat_issue_and_withdraw_drops_the_reissue() {
    let prompt = prompt_using(
        &[],
        &[
            (
                "Main",
                "local child = tasks.spawn('../Child')\n\
                 models.infer('main_gate')\n\
                 tasks.send(child, 'steer')\n\
                 local _t, _ok, res = tasks.join_any({ child })\n\
                 return res",
            ),
            (
                "Child",
                "models.infer('child_gate')\n\
                 messages:user('go')\n\
                 local ok, err = pcall(models.loop)\n\
                 return ok and 'ok' or ('false:' .. err.kind)",
            ),
        ],
    );

    let child_gate = Arc::new(Notify::new());
    let main_gate = Arc::new(Notify::new());
    let arrived = Arc::new(AtomicUsize::new(0));
    let loop_calls = Arc::new(AtomicUsize::new(0));
    let (cg_b, mg_b, arrived_b, loop_b) = (
        Arc::clone(&child_gate),
        Arc::clone(&main_gate),
        Arc::clone(&arrived),
        Arc::clone(&loop_calls),
    );
    let broker = ScriptedBroker::new(move |round, messages| {
        if round.origin == runvil_engine::event::ReplyOrigin::Chat {
            loop_b.fetch_add(1, Ordering::SeqCst);
            return Box::pin(async { reply("unwanted") });
        }
        let is_child = messages
            .last()
            .is_some_and(|message| message.content().contains("child_gate"));
        let gate = if is_child {
            Arc::clone(&cg_b)
        } else {
            Arc::clone(&mg_b)
        };
        let arrived = Arc::clone(&arrived_b);
        Box::pin(async move {
            arrived.fetch_add(1, Ordering::SeqCst);
            gate.notified().await;
            reply(if is_child { "child-ok" } else { "main-ok" })
        })
    });

    let records = Arc::new(MemoryRecorder::new());
    let mg_hook = Arc::clone(&main_gate);
    let (recorder, slot) = hooked_recorder(&records, move |record, control| {
        if record.kind == RecordKind::Answer && record.payload["Chat"]["Ok"]["reply"] == "child-ok"
        {
            mg_hook.notify_one();
        }
        if is_event(record, "inbox_message") && record.task_id == "0.0" {
            control.stop_round();
        }
    });
    let harness = launch(bare_host(), &prompt, setup(recorder, broker));
    slot.set(harness.control()).unwrap();

    let report = run_beside(harness, |_control| async move {
        until("both infer gates are in flight", || {
            arrived.load(Ordering::SeqCst) == 2
        })
        .await;
        child_gate.notify_one();
    })
    .await
    .expect("the run is reported");

    assert_eq!(report.result, Ok("false:canceled".to_owned()));
    assert_eq!(loop_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stops_after_render_lands_drop_chat_rounds_unstarted() {
    // 1. Stop during deliver after Render lands
    let deliver_prompt = prompt_using(
        &["tests/render"],
        &[(
            "Only",
            "tools.offer('render/ping')\n\
             messages:user('hi')\n\
             local ok, err = pcall(models.loop)\n\
             local status = ok and 'ok' or ('false:' .. err.kind)\n\
             return status .. '|' .. (ok and 'none' or tasks.receive())",
        )],
    );
    let gate = Arc::new(Notify::new());
    let entered = Arc::new(Notify::new());
    let broker = ScriptedBroker::replying();
    let rounds = broker.rounds();
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if is_event(record, "inbox_message") {
            control.stop_round();
        }
    });
    let harness = launch(
        gated_render_host(&gate, &entered),
        &deliver_prompt,
        setup(recorder, broker),
    );
    slot.set(harness.control()).unwrap();
    let report = run_beside(harness, |control| async move {
        entered.notified().await;
        gate.notify_one();
        assert!(control.send("msg".to_owned()));
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("false:canceled|msg".to_owned()));
    assert_eq!(rounds.lock().unwrap().len(), 0);

    // 2. Stop during sibling answer after Render lands
    let sibling_prompt = prompt_using(
        &["tests/render"],
        &[
            (
                "Main",
                "local child = tasks.spawn('../Child')\n\
                 models.infer('ping')\n\
                 local _t, _ok, res = tasks.join_any({ child })\n\
                 return res",
            ),
            (
                "Child",
                "tools.offer('render/ping')\n\
                 messages:user('hi')\n\
                 local ok, err = pcall(models.loop)\n\
                 return ok and 'ok' or ('false:' .. err.kind)",
            ),
        ],
    );
    let render_gate = Arc::new(Notify::new());
    let render_entered = Arc::new(Notify::new());
    let ping_gate = Arc::new(Notify::new());
    let ping_entered = Arc::new(Notify::new());
    let loop_calls = Arc::new(AtomicUsize::new(0));
    let (pg, pe, lc) = (
        Arc::clone(&ping_gate),
        Arc::clone(&ping_entered),
        Arc::clone(&loop_calls),
    );
    let broker = ScriptedBroker::new(move |round, _messages| {
        if round.origin == runvil_engine::event::ReplyOrigin::Chat {
            lc.fetch_add(1, Ordering::SeqCst);
            return Box::pin(async { reply("unwanted") });
        }
        let pg = Arc::clone(&pg);
        let pe = Arc::clone(&pe);
        Box::pin(async move {
            pe.notify_one();
            pg.notified().await;
            reply("pong")
        })
    });
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if record.kind == RecordKind::Answer && record.payload.get("Chat").is_some() {
            control.stop_round();
        }
    });
    let harness = launch(
        gated_render_host(&render_gate, &render_entered),
        &sibling_prompt,
        setup(recorder, broker),
    );
    slot.set(harness.control()).unwrap();
    let report = run_beside(harness, |_control| async move {
        tokio::join!(render_entered.notified(), ping_entered.notified());
        render_gate.notify_one();
        ping_gate.notify_one();
    })
    .await
    .expect("the run is reported");
    assert_eq!(report.result, Ok("false:canceled".to_owned()));
    assert_eq!(loop_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_stop_raised_as_the_rendered_step_records_its_round_drops_it_after_the_waiting_message() {
    let prompt = "---\nname: render-record-stop\ndescription: d\nrunvil: 0\n\
        uses:\n  - tests/render\n---\n\n\
        ## Only\n\n```lua\n\
        tools.offer('render/ping')\n\
        messages:user('hi')\n\
        local ok, err = pcall(models.loop)\n\
        local status = ok and 'ok' or ('false:' .. err.kind)\n\
        return status .. '|' .. (ok and 'none' or tasks.receive())\n```\n";

    let gate = Arc::new(Notify::new());
    let entered = Arc::new(Notify::new());
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if record.kind == RecordKind::Effect && record.payload.get("Chat").is_some() {
            control.stop_round();
        }
    });
    let harness = launch(
        gated_render_host(&gate, &entered),
        prompt,
        setup(recorder, ScriptedBroker::replying()),
    );
    slot.set(harness.control()).unwrap();

    let report = run_beside(harness, |control| async move {
        entered.notified().await;
        gate.notify_one();
        assert!(control.send("msg".to_owned()));
    })
    .await
    .expect("the run is reported");
    let trail = records.records(report.run_id);
    let message = trail
        .iter()
        .position(|record| is_event(record, "inbox_message"));
    let dropped = trail
        .iter()
        .position(|record| record.kind == RecordKind::Answer && record.payload == json!("Dropped"));

    assert_eq!(
        (
            report.result,
            message
                .zip(dropped)
                .map(|(message, dropped)| message < dropped)
        ),
        (Ok("false:canceled|msg".to_owned()), Some(true)),
        "the message the rendered step waits for goes to the run first, and the stop's drop is recorded after its event"
    );
}

#[tokio::test]
async fn a_stop_that_drops_a_held_round_after_a_render_landed_still_drops_the_chat() {
    let prompt = "---\nname: render-sibling-held-stop\ndescription: d\nrunvil: 0\n\
        uses:\n  - tests/render\n---\n\n\
        ## Main\n\n```lua\n\
        local child = tasks.spawn('../Child')\n\
        local holder = tasks.spawn('../Holder')\n\
        models.infer('ping')\n\
        local _t, _ok, res = tasks.join_any({ child })\n\
        local _h, _held_ok, held = tasks.join_any({ holder })\n\
        return res .. '|holder:' .. held\n```\n\n\
        ## Child\n\n```lua\n\
        tools.offer('render/ping')\n\
        messages:user('hi')\n\
        local ok, err = pcall(models.loop)\n\
        return ok and 'ok' or ('false:' .. err.kind)\n```\n\n\
        ## Holder\n\n```lua\n\
        return tostring(pcall(models.infer, 'held'))\n```\n";

    let render_gate = Arc::new(Notify::new());
    let render_entered = Arc::new(Notify::new());
    let ping_gate = Arc::new(Notify::new());
    let ping_entered = Arc::new(Notify::new());
    let loop_calls = Arc::new(AtomicUsize::new(0));
    let (pg, pe, lc) = (
        Arc::clone(&ping_gate),
        Arc::clone(&ping_entered),
        Arc::clone(&loop_calls),
    );
    let broker = ScriptedBroker::new(move |round, messages| {
        if round.origin == runvil_engine::event::ReplyOrigin::Chat {
            lc.fetch_add(1, Ordering::SeqCst);
            return Box::pin(async { reply("unwanted") });
        }
        if messages
            .last()
            .is_some_and(|message| message.content() == "held")
        {
            return Box::pin(std::future::pending());
        }
        let pg = Arc::clone(&pg);
        let pe = Arc::clone(&pe);
        Box::pin(async move {
            pe.notify_one();
            pg.notified().await;
            reply("pong")
        })
    });

    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if record.kind == RecordKind::Answer && record.payload.get("Chat").is_some() {
            control.stop_round();
        }
    });
    let harness = launch(
        gated_render_host(&render_gate, &render_entered),
        prompt,
        setup(recorder, broker),
    );
    slot.set(harness.control()).unwrap();

    let report = run_beside(harness, |_control| async move {
        tokio::join!(render_entered.notified(), ping_entered.notified());
        render_gate.notify_one();
        ping_gate.notify_one();
    })
    .await
    .expect("the run is reported");

    assert_eq!(
        (report.result, loop_calls.load(Ordering::SeqCst)),
        (Ok("false:canceled|holder:false".to_owned()), 0),
        "the stop answers the held round, and the extra check before the step still drops the \
         Chat round the Render queued"
    );
}

/// A Pack whose `hold` tool yields once cooperatively and then parks on
/// `gate`.
struct YieldingHoldPack {
    id: runvil_plugin::PackId,
    gate: Arc<Notify>,
}

impl runvil_plugin::Pack for YieldingHoldPack {
    fn tools(&self) -> Vec<runvil_plugin::ToolInfo> {
        let tool_id = runvil_plugin::ToolId::parse(&format!("{}/hold", self.id)).unwrap();
        vec![tool_id.into_tool_info("hold", json!({"type": "object"}))]
    }

    fn call<'a>(
        &'a self,
        _cx: runvil_plugin::ToolContext<'a>,
        _args: serde_json::Value,
    ) -> runvil_engine::BoxFuture<'a, Result<runvil_plugin::ToolOutput, runvil_engine::Error>> {
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if !yielded {
                    yielded = true;
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                }
                std::task::Poll::Ready(())
            })
            .await;
            gate.notified().await;
            Ok(runvil_plugin::ToolOutput::trusted("held"))
        })
    }
}

fn yielding_hold_host(tool_gate: &Arc<Notify>) -> Arc<harness_runner::Host> {
    let tg = Arc::clone(tool_gate);
    harness_runner::Host::builder(harness_runner::FindTextPrompt::new("unused", ""))
        .with_rust_plugin(move |packs| {
            packs.insert(
                runvil_plugin::PackInfo::new("tests/yield"),
                move |id: &runvil_plugin::PackId| {
                    Ok(Arc::new(YieldingHoldPack {
                        id: id.clone(),
                        gate: Arc::clone(&tg),
                    }) as Arc<dyn runvil_plugin::Pack>)
                },
            )
        })
        .build()
}

fn yielding_landed_broker(
    round_gate: &Arc<Notify>,
    child_round_gate: &Arc<Notify>,
    main_started: &Arc<AtomicUsize>,
) -> ScriptedBroker {
    let (rg_b, crg_b, ms_b) = (
        Arc::clone(round_gate),
        Arc::clone(child_round_gate),
        Arc::clone(main_started),
    );
    ScriptedBroker::new(move |_round, messages| {
        let last = messages
            .last()
            .map(|message| message.content().to_owned())
            .unwrap_or_default();
        if last == "tools" {
            let crg = Arc::clone(&crg_b);
            return Box::pin(async move {
                crg.notified().await;
                let calls = (1..=3)
                    .map(|i| {
                        runvil_engine::model::ToolCall::from_parts(
                            format!("c{i}"),
                            "yield_hold",
                            json!({}),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                runvil_engine::model::Completion::from_result(
                    runvil_engine::model::CompletionResult::ToolCalls(calls),
                    crate::scripted::MODEL,
                )
                .map(Box::new)
            });
        }
        if last == "hi" {
            let rg = Arc::clone(&rg_b);
            let ms = Arc::clone(&ms_b);
            return Box::pin(async move {
                ms.fetch_add(1, Ordering::SeqCst);
                rg.notified().await;
                reply("first")
            });
        }
        Box::pin(async move { reply(format!("re: {last}")) })
    })
}

#[tokio::test]
async fn a_send_behind_two_yielding_effects_does_not_drop_a_ready_chat_completion() {
    let prompt = prompt_using(
        &["tests/yield"],
        &[
            (
                "Main",
                "local child = tasks.spawn('../Child')\n\
                 messages:user('hi')\n\
                 models.loop()\n\
                 tasks.cancel(child)\n\
                 return messages[#messages].content",
            ),
            (
                "Child",
                "tools.offer('yield/hold')\n\
                 messages:user('tools')\n\
                 models.loop()\n\
                 return 'child'",
            ),
        ],
    );

    let tool_gate = Arc::new(Notify::new());
    let round_gate = Arc::new(Notify::new());
    let child_round_gate = Arc::new(Notify::new());
    let main_started = Arc::new(AtomicUsize::new(0));
    let host = yielding_hold_host(&tool_gate);
    let broker = yielding_landed_broker(&round_gate, &child_round_gate, &main_started);

    let records = Arc::new(MemoryRecorder::new());
    let tool_effects = Arc::new(AtomicUsize::new(0));
    let rg_hook = Arc::clone(&round_gate);
    let (recorder, slot) = hooked_recorder(&records, move |record, control| {
        if record.kind == RecordKind::Effect
            && record.payload.get("ToolCall").is_some()
            && tool_effects.fetch_add(1, Ordering::SeqCst) == 2
        {
            rg_hook.notify_one();
            assert!(control.send("more".to_owned()));
        }
    });
    let harness = launch(host, &prompt, setup(recorder, broker));
    slot.set(harness.control()).unwrap();

    let report = run_beside(harness, |_control| async move {
        until("main round is in flight", || {
            main_started.load(Ordering::SeqCst) == 1
        })
        .await;
        child_round_gate.notify_one();
    })
    .await
    .expect("the run is reported");
    tool_gate.notify_waiters();

    let main_chats: Vec<serde_json::Value> = records
        .records(report.run_id)
        .into_iter()
        .filter(|record| record.kind == RecordKind::Answer && record.task_id == "0")
        .map(|record| record.payload)
        .collect();
    assert_eq!(main_chats.len(), 2);
    assert_eq!(main_chats[0]["Chat"]["Ok"]["reply"], "first");
}
