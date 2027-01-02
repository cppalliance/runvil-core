//! Standalone controls, without a replay history or an inherited answer.
use super::*;

// Three root events, then three events and one request per worker.
const WAIT: ControlPoint = ControlPoint {
    after: 11,
    ..FIRST_WAIT
};
const CANCEL: ControlPoint = ControlPoint {
    at: StopCheck::AfterStep,
    ..WAIT
};
const CHAT_FIRST: &str = "'chat', 'tool'";
const TOOL_FIRST: &str = "'tool', 'chat'";

#[derive(Default)]
struct Mixed {
    recorder: Arc<History>,
    broker: Arc<RoundBroker>,
    probe: Arc<Probe>,
}

impl Mixed {
    fn new(action: ProbeAction) -> Self {
        Self {
            probe: Arc::new(Probe {
                action,
                ..Probe::default()
            }),
            ..Self::default()
        }
    }

    fn setup(&self) -> RunSetup {
        RunSetup::new(self.recorder.clone(), self.broker.clone(), Arc::new(Unused))
    }

    fn harness(&self, setup: RunSetup, items: &str) -> Harness {
        let lua = format!(
            "tasks.fanout('Worker', {{{items}}})\nreturn 'done'\n```\n\n\
            ### Worker\n\n```lua\n\
            if item == 'chat' then return models.infer('hello') end\n\
            {PROBE_CALL}"
        );
        with_probe(setup, &self.probe, &lua)
    }

    fn cancel(&self, items: &str) -> Harness {
        self.harness(
            self.setup().controls(vec![(CANCEL, Control::Cancel)]),
            items,
        )
    }

    fn assert_counts(&self, tools: usize) {
        assert_eq!(
            (
                self.broker.calls.lock().unwrap().len(),
                self.broker.first_polls.load(Ordering::SeqCst),
                self.probe.calls.load(Ordering::SeqCst)
            ),
            (0, 0, tools),
            "inference attempts, polls, tool calls"
        );
    }

    fn assert_dropped(&self, report: &RunReport, items: &str, file: Option<ControlPoint>) {
        assert!(
            report.result.as_ref().is_err_and(Error::is_canceled),
            "{:?}",
            report.result
        );
        let records = self.recorder.recorder.records(report.run_id);
        let issued: Vec<_> = records
            .iter()
            .filter(|r| r.kind == RecordKind::Effect)
            .collect();
        let answers: Vec<_> = records
            .iter()
            .filter(|r| r.kind == RecordKind::Answer)
            .collect();
        assert_eq!(
            issued.len(),
            items.split(',').count() + usize::from(file.is_some())
        );
        assert_eq!(answers.len(), issued.len());
        for (item, row) in items.split(", ").zip(&issued) {
            let kind = if item == "'chat'" { "Chat" } else { "ToolCall" };
            assert!(row.payload.get(kind).is_some(), "{row:?}");
        }
        for row in &issued {
            assert_eq!(
                answers
                    .iter()
                    .filter(|a| a.effect_id == row.effect_id && a.payload == "Dropped")
                    .count(),
                1
            );
        }
        if let Some(point) = file {
            let parent = issued
                .iter()
                .find(|r| r.payload.get("ToolCall").is_some())
                .unwrap()
                .effect_id
                .unwrap();
            let request = issued.last().unwrap();
            let child = request.effect_id.unwrap();
            assert_ne!(parent, child);
            assert_eq!(request.payload["Vfs"]["call"], parent);
            let controls = self.recorder.controls.lock().unwrap();
            assert!(
                matches!(controls.last(), Some((at, Control::Cancel)) if *at == point),
                "{controls:?}"
            );
        }
    }
}

async fn bounded(harness: Harness) -> Result<RunReport, Error> {
    tokio::time::timeout(Duration::from_secs(5), harness.run())
        .await
        .expect("standalone wait must settle")
}

async fn reading(items: &str) {
    let case = Mixed::default();
    let result = bounded(case.cancel(items)).await;
    case.assert_counts(1);
    case.assert_dropped(&result.unwrap(), items, Some(CANCEL));
}

async fn returning(items: &str) {
    let case = Mixed::new(ProbeAction::Return);
    let result = bounded(case.cancel(items)).await;
    case.assert_counts(1);
    assert_eq!(result.unwrap_err().code, ErrorCode::RecorderFailed);
    assert!(case.recorder.controls.lock().unwrap().is_empty());
}

async fn blocked(items: &str) {
    let case = Mixed::new(ProbeAction::Block);
    let harness = case.cancel(items);
    let control = harness.control();
    let mut run = std::pin::pin!(bounded(harness));
    let first = run.as_mut().now_or_never();
    case.assert_counts(1);
    assert!(first.is_none());
    control.cancel();
    case.assert_dropped(&run.await.unwrap(), items, None);
    assert!(matches!(
        case.recorder.controls.lock().unwrap().as_slice(),
        [(WAIT, Control::Cancel)]
    ));
    case.assert_counts(1);
}

#[tokio::test]
async fn chat_then_reading_tool() {
    reading(CHAT_FIRST).await;
}
#[tokio::test]
async fn reading_tool_then_chat() {
    reading(TOOL_FIRST).await;
}
#[tokio::test]
async fn chat_then_returning_tool() {
    returning(CHAT_FIRST).await;
}
#[tokio::test]
async fn returning_tool_then_chat() {
    returning(TOOL_FIRST).await;
}
#[tokio::test]
async fn chat_then_blocked_tool() {
    blocked(CHAT_FIRST).await;
}
#[tokio::test]
async fn blocked_tool_then_chat() {
    blocked(TOOL_FIRST).await;
}

#[tokio::test]
async fn cap_one_releases_the_first_tool_and_drops_the_queue() {
    let case = Mixed::default();
    let items = "'tool', 'chat', 'tool'";
    let point = ControlPoint {
        after: 15,
        ..CANCEL
    };
    let mut setup = case.setup().controls(vec![(point, Control::Cancel)]);
    setup.max_tool_calls_in_flight = std::num::NonZeroUsize::MIN;
    let result = bounded(case.harness(setup, items)).await;
    case.assert_counts(1);
    case.assert_dropped(&result.unwrap(), items, Some(point));
}

#[tokio::test]
async fn unavailable_chat_does_not_refuse_a_tool_only_wait() {
    let case = Mixed::default();
    let start = ControlPoint {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
    };
    let setup = RunSetup::offline(
        case.recorder.clone(),
        Error::unavailable(),
        Arc::new(Unused),
    )
    .controls(vec![
        (start, switch_to("live")),
        (start, Control::Refusal(None)),
        (CANCEL, Control::Cancel),
    ]);
    let result = bounded(case.harness(setup, CHAT_FIRST)).await;
    let controls = case.recorder.controls.lock().unwrap();
    assert!(
        matches!(
            controls.as_slice(),
            [
                (_, Control::Catalog(..)),
                (_, Control::Refusal(None)),
                (CANCEL, Control::Cancel)
            ]
        ),
        "{controls:?}"
    );
    drop(controls);
    case.assert_counts(1);
    case.assert_dropped(&result.unwrap(), CHAT_FIRST, Some(CANCEL));
}

#[tokio::test]
async fn waiting_stop_counts_both_pending_effects_before_cancellation() {
    let case = Mixed::default();
    let setup = case
        .setup()
        .controls(vec![(WAIT, Control::Stop(2)), (WAIT, Control::Cancel)]);
    let report = bounded(case.harness(setup, CHAT_FIRST)).await.unwrap();
    case.assert_counts(0);
    assert!(matches!(
        case.recorder.controls.lock().unwrap().as_slice(),
        [(WAIT, Control::Stop(2)), (WAIT, Control::Cancel)]
    ));
    case.assert_dropped(&report, CHAT_FIRST, None);
}

#[tokio::test]
async fn wrong_waiting_stop_count_fails_before_dispatch() {
    let case = Mixed::default();
    let setup = case.setup().controls(vec![(WAIT, Control::Stop(1))]);
    let error = bounded(case.harness(setup, CHAT_FIRST)).await.unwrap_err();
    assert!(error.message.contains("the stop reached 2"), "{error}");
    case.assert_counts(0);
}

#[tokio::test]
async fn file_step_can_still_apply_a_before_step_switch() {
    let case = Mixed::default();
    let before = ControlPoint {
        at: StopCheck::BeforeStep,
        ..FIRST_WAIT
    };
    let after = ControlPoint {
        at: StopCheck::AfterStep,
        ..FIRST_WAIT
    };
    let setup = case
        .setup()
        .controls(vec![(before, switch_to("next")), (after, Control::Cancel)]);
    let report = bounded(with_probe(setup, &case.probe, PROBE_CALL))
        .await
        .unwrap();
    assert!(report.result.unwrap_err().is_canceled());
    assert!(matches!(case.recorder.controls.lock().unwrap().as_slice(),
        [(p, Control::Catalog(..)), (q, Control::Cancel)] if *p == before && *q == after));
    case.assert_counts(1);
}

#[tokio::test]
async fn ordinary_wait_polls_both_chat_and_tool() {
    let case = Mixed::new(ProbeAction::Return);
    let report = bounded(case.harness(case.setup(), TOOL_FIRST))
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(case.probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(*case.broker.calls.lock().unwrap(), [model("live")]);
    assert_eq!(case.broker.first_polls.load(Ordering::SeqCst), 1);
}
