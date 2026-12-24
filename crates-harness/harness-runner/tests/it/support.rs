//! Fixtures shared by the runner's suites: prompt frontmatter builders,
//! record query helpers, fake performers and Packs that answer by script,
//! a Pack registry holding a suite's Packs, and shared `RunRecorder` wrappers.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::Duration;

use harness_runner::performers::{InferenceBroker, OfflineBroker, PieceSink, Timer};
use harness_runner::recorder::{
    MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder, StopAt, make_recorder_error,
};
use harness_runner::{Harness, Host, PromptSet, RunControl, RunSetup};
use runvil_engine::effect::Round;
use runvil_engine::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog};
use runvil_engine::{BoxFuture, Error, ErrorCode};
use runvil_engine::{Prompt, PromptFinder, RunSeed};
use runvil_engine::{ToolId, ToolInfo, ToolOutput};
use runvil_plugin::{Pack, PackId, PackInfo, PackRegistry, ToolContext};
use serde_json::{Value, json};

/// The fixed seed every fixture recorded meta takes.
pub(crate) const TEST_SEED: RunSeed = RunSeed::from_bytes([7; 32]);

/// Asserts a run's `result` is a cancel: the error whose code is `canceled`.
#[track_caller]
pub(crate) fn assert_canceled(result: &Result<String, Error>) {
    assert!(
        result.as_ref().is_err_and(Error::is_canceled),
        "the run ends canceled: {result:?}"
    );
}

/// Yields until `condition` holds, or fails naming `what`.
pub(crate) async fn until(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..10_000 {
        if condition() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{what}");
}

/// Yields 16 times so a concurrent run beside the test settles.
pub(crate) async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Asserts every effect record has exactly one answer record after it with
/// matching `task_id` and `task_seq`.
#[track_caller]
pub(crate) fn assert_one_answer_per_effect(records: &[Record]) {
    let effects: Vec<(usize, &Record)> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.kind == RecordKind::Effect)
        .collect();
    let answers: Vec<(usize, &Record)> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.kind == RecordKind::Answer)
        .collect();
    assert_eq!(effects.len(), answers.len(), "one answer per effect");
    for (position, effect) in effects {
        let id = effect.effect_id.expect("an effect record names its id");
        let matching: Vec<&(usize, &Record)> = answers
            .iter()
            .filter(|(_, answer)| answer.effect_id == Some(id))
            .collect();
        assert_eq!(matching.len(), 1, "effect {id} has exactly one answer");
        let (answer_position, answer) = *matching[0];
        assert!(answer_position > position, "the answer follows its effect");
        assert_eq!(answer.task_id, effect.task_id);
        assert_eq!(answer.task_seq, effect.task_seq);
    }
}

/// The answer payloads of the effects whose record payload is keyed by
/// `kind` and whose body passes `filter`, in effect order.
pub(crate) fn answers_where(
    records: &[Record],
    kind: &str,
    filter: impl Fn(&Value) -> bool,
) -> Vec<Value> {
    records
        .iter()
        .filter(|record| record.kind == RecordKind::Effect)
        .filter_map(|effect| {
            let body = effect.payload.get(kind)?;
            filter(body).then_some(effect.effect_id)
        })
        .map(|id| {
            records
                .iter()
                .find(|record| record.kind == RecordKind::Answer && record.effect_id == id)
                .expect("every effect is answered")
                .payload
                .clone()
        })
        .collect()
}

/// The answer payloads of every effect of `kind`, in effect order.
pub(crate) fn answers_to(records: &[Record], kind: &str) -> Vec<Value> {
    answers_where(records, kind, |_| true)
}

/// Whether `record` is an event of `kind`.
pub(crate) fn is_event(record: &Record, kind: &str) -> bool {
    record.kind == RecordKind::Event && record.payload["kind"] == kind
}

/// How many times `records` show the chain of `task` parked on its empty inbox.
pub(crate) fn inbox_waits(records: &[Record], task: &str) -> usize {
    records
        .iter()
        .filter(|record| record.task_id == task && is_event(record, "inbox_waiting"))
        .count()
}

/// How many times `records` show the main chain parked on its empty inbox.
pub(crate) fn main_waits(records: &[Record]) -> usize {
    inbox_waits(records, "0")
}

/// Whether `record` is the effect record of a `store.write`.
pub(crate) fn is_store_write(record: &Record) -> bool {
    record.kind == RecordKind::Effect && record.payload["Vfs"]["op"].get("Write").is_some()
}

pub(crate) type Make = fn(&PackId) -> Result<Arc<dyn Pack>, Error>;

pub(crate) fn registry(packs: &[(PackInfo, Make)]) -> PackRegistry {
    let mut registry = PackRegistry::new();
    for (info, make) in packs {
        registry.insert(*info, *make).unwrap();
    }
    registry
}

pub(crate) fn host_finding(packs: PackRegistry, prompts: Arc<dyn PromptFinder>) -> Arc<Host> {
    Host::builder(prompts)
        .with_rust_plugin(move |registry| {
            *registry = packs;
            Ok(())
        })
        .build()
}

pub(crate) fn host_over(packs: PackRegistry) -> Arc<Host> {
    host_finding(packs, Arc::new(PromptSet::new()))
}

pub(crate) fn bare_host() -> Arc<Host> {
    Host::builder(Arc::new(PromptSet::new())).build()
}

pub(crate) fn parsed(source: &str) -> Arc<Prompt> {
    let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "prompt");
    Arc::new(prompt.expect("the suite's prompt parses"))
}

/// Builds a prompt source string declaring `uses` and containing `sections`
/// (`(heading, lua)` pairs).
pub(crate) fn prompt_using(uses: &[&str], sections: &[(&str, &str)]) -> String {
    let mut source =
        String::from("---\nname: runner-test\ndescription: a runner fixture\nrunvil: 0\n");
    if !uses.is_empty() {
        source.push_str("uses:\n");
        for u in uses {
            writeln!(source, "  - {u}").expect("write to String");
        }
    }
    source.push_str("---\n");
    for (name, lua) in sections {
        write!(source, "\n## {name}\n\n```lua\n{lua}\n```\n").expect("write to String");
    }
    source
}

/// Builds a one-section (`## Only`) prompt source string running `lua`.
pub(crate) fn lua_prompt(lua: &str) -> String {
    prompt_using(&[], &[("Only", lua)])
}

pub(crate) const WAITS: &str = "return tools.call('runner/wait')";

pub(crate) fn wait_tool() -> ToolInfo {
    ToolId::parse("runner/wait")
        .expect("the wait tool id is valid")
        .into_tool_info(
            "Wait until the test's tool performer answers.",
            json!({ "type": "object", "properties": {} }),
        )
}

pub(crate) fn host_with_tool(tool: impl Pack + 'static) -> Arc<Host> {
    let tool: Arc<dyn Pack> = Arc::new(tool);
    Host::builder(Arc::new(PromptSet::new()))
        .with_rust_plugin(move |packs| {
            let tool = Arc::clone(&tool);
            packs.insert(PackInfo::new("tests/runner"), move |_: &PackId| {
                Ok(Arc::clone(&tool))
            })
        })
        .build()
}

pub(crate) fn harness_with(
    prompt: Arc<Prompt>,
    setup: RunSetup,
    tool: impl Pack + 'static,
) -> Harness {
    Harness::new(host_with_tool(tool), prompt, setup)
}

pub(crate) async fn drive_prompt(
    prompt: Arc<Prompt>,
    setup: RunSetup,
    tool: impl Pack + 'static,
) -> Result<String, Error> {
    harness_with(prompt, setup, tool)
        .run()
        .await
        .and_then(|report| report.result)
}

/// Cancel at an observed recorder milestone, independent of machine load.
pub(crate) async fn cancel_when(
    prompt: Arc<Prompt>,
    setup: RunSetup,
    tool: impl Pack + 'static,
    ready: impl Fn() -> bool,
) -> Result<String, Error> {
    let harness = harness_with(prompt, setup, tool);
    let control = harness.control();
    let run = harness.run();
    tokio::pin!(run);
    let wait = async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        report = &mut run => report.and_then(|report| report.result),
        result = tokio::time::timeout(Duration::from_secs(5), wait) => {
            result.expect("the recorder reached the cancellation point");
            control.cancel();
            run.await.and_then(|report| report.result)
        }
    }
}

pub(crate) async fn drive_canceling(
    prompt: Arc<Prompt>,
    setup: RunSetup,
    tool: impl Pack + 'static,
    delay: Duration,
) -> Result<String, Error> {
    let harness = harness_with(prompt, setup, tool);
    let control = harness.control();
    cancel_control_after(&control, delay);
    harness.run().await.and_then(|report| report.result)
}

pub(crate) fn cancel_control_after(control: &RunControl, delay: Duration) {
    let trigger = control.clone();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        trigger.cancel();
    });
}

pub(crate) fn prompt_of_sections(sections: &[(&str, &str)]) -> Arc<Prompt> {
    parsed(&prompt_using(&[], sections))
}

pub(crate) fn prompt_of(lua: &str) -> Arc<Prompt> {
    prompt_of_sections(&[("Only", lua)])
}

pub(crate) fn prompt_with_child(main: &str, child: &str) -> Arc<Prompt> {
    prompt_of_sections(&[("Main", main), ("Child", child)])
}

pub(crate) const TIMED_MAIN: &str = "local t = tasks.spawn('../Child')\n\
     local _first, _ok, result = tasks.join_any({ t }, { timeout = 30 })\n\
     return result";

pub(crate) struct Unused;

impl InferenceBroker for Unused {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        OfflineBroker.models()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn chat(
        &self,
        _binding: ModelBinding,
        _messages: Vec<Message>,
        _tools: Vec<Arc<ToolInfo>>,
        _options: CompletionOptions,
        _round: Round,
        _on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        unreachable!("no test issues a Chat effect")
    }
}

impl Pack for Unused {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        unreachable!("this test issues no ToolCall effect")
    }
}

impl Timer for Unused {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        unreachable!("no test issues a Timer effect")
    }
}

pub(crate) fn loop_setup(recorder: Arc<dyn RunRecorder>) -> RunSetup {
    RunSetup::new(recorder, Arc::new(Unused), Arc::new(Unused))
}

pub(crate) fn timed_loop_setup(recorder: Arc<dyn RunRecorder>, timer: Arc<dyn Timer>) -> RunSetup {
    RunSetup {
        timer,
        ..loop_setup(recorder)
    }
}

pub(crate) struct TextTool(pub(crate) &'static str);

impl Pack for TextTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let text = self.0;
        Box::pin(async move { Ok(ToolOutput::trusted(text)) })
    }
}

pub(crate) struct PendingTool;

impl Pack for PendingTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(std::future::pending())
    }
}

pub(crate) struct PanickingTool;

impl Pack for PanickingTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(std::future::poll_fn(
            |_cx| -> Poll<Result<ToolOutput, Error>> {
                panic!("the tool performer panics instead of answering")
            },
        ))
    }
}

pub(crate) struct ClosingTool {
    pub(crate) recorder: Arc<MemoryRecorder>,
    pub(crate) run_id: RunId,
}

impl Pack for ClosingTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let recorder = Arc::clone(&self.recorder);
        let run_id = self.run_id;
        Box::pin(async move {
            recorder
                .end_run(run_id, Err(Error::canceled()))
                .await
                .expect("the open run ends");
            Ok(ToolOutput::trusted("late"))
        })
    }
}

/// A recorder that refuses one chosen call (or every append with `Io`) and
/// keeps the rest in memory.
pub(crate) struct FailingRecorder {
    inner: MemoryRecorder,
    fail_on: usize,
    refuse_all_appends: bool,
    calls: AtomicUsize,
    begun: Mutex<Vec<RunId>>,
}

impl FailingRecorder {
    pub(crate) fn failing_on(call: usize) -> Self {
        Self {
            inner: MemoryRecorder::new(),
            fail_on: call,
            refuse_all_appends: false,
            calls: AtomicUsize::new(0),
            begun: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn refusing_appends() -> Self {
        Self {
            inner: MemoryRecorder::new(),
            fail_on: usize::MAX,
            refuse_all_appends: true,
            calls: AtomicUsize::new(0),
            begun: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn begun(&self) -> Vec<RunId> {
        self.begun.lock().unwrap().clone()
    }

    pub(crate) fn never_failing() -> Self {
        Self::failing_on(usize::MAX)
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub(crate) fn inner(&self) -> &MemoryRecorder {
        &self.inner
    }

    fn count(&self) -> Result<(), Error> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.fail_on {
            return Err(make_recorder_error(format!(
                "the fixture recorder refuses call {call}"
            )));
        }
        Ok(())
    }
}

impl RunRecorder for FailingRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            self.count()?;
            let run = self.inner.begin_run(meta).await?;
            self.begun.lock().unwrap().push(run);
            Ok(run)
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            if self.refuse_all_appends {
                let code = ErrorCode::Io;
                return Err(Error::new(code, "the disk is full", code.prose()));
            }
            self.count()?;
            self.inner.append(run, record).await
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.count()?;
            self.inner.record_stop(run, stop).await
        })
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.count()?;
            self.inner.end_run(run, result).await
        })
    }
}

type AppendHook = dyn Fn(&Record, &RunControl) + Send + Sync;
type EndHook = dyn Fn(&RunControl) + Send + Sync;

/// A recorder that forwards to `records` and invokes a hook on each `append`
/// or `end_run` once the run's [`RunControl`] is placed in `control`.
pub(crate) struct HookedRecorder {
    records: Arc<MemoryRecorder>,
    control: Arc<OnceLock<RunControl>>,
    on_append: Option<Box<AppendHook>>,
    on_end: Option<Box<EndHook>>,
}

impl RunRecorder for HookedRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.records.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        if let (Some(hook), Some(control)) = (&self.on_append, self.control.get()) {
            hook(&record, control);
        }
        self.records.append(run, record)
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.records.record_stop(run, stop)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        if let (Some(hook), Some(control)) = (&self.on_end, self.control.get()) {
            hook(control);
        }
        self.records.end_run(run, result)
    }
}

pub(crate) fn hooked_recorder(
    records: &Arc<MemoryRecorder>,
    hook: impl Fn(&Record, &RunControl) + Send + Sync + 'static,
) -> (Arc<HookedRecorder>, Arc<OnceLock<RunControl>>) {
    let slot = Arc::new(OnceLock::new());
    let recorder = HookedRecorder {
        records: Arc::clone(records),
        control: Arc::clone(&slot),
        on_append: Some(Box::new(hook)),
        on_end: None,
    };
    (Arc::new(recorder), slot)
}

pub(crate) fn hooked_end_recorder(
    records: &Arc<MemoryRecorder>,
    hook: impl Fn(&RunControl) + Send + Sync + 'static,
) -> (Arc<HookedRecorder>, Arc<OnceLock<RunControl>>) {
    let slot = Arc::new(OnceLock::new());
    let recorder = HookedRecorder {
        records: Arc::clone(records),
        control: Arc::clone(&slot),
        on_append: None,
        on_end: Some(Box::new(hook)),
    };
    (Arc::new(recorder), slot)
}

pub(crate) struct RaiseOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for RaiseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
pub(crate) struct PendingTimer {
    pub(crate) dropped: Arc<AtomicBool>,
}

impl Timer for PendingTimer {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        let raise = RaiseOnDrop(Arc::clone(&self.dropped));
        Box::pin(async move {
            let _raise = raise;
            std::future::pending::<()>().await;
        })
    }
}

pub(crate) struct GatedTool {
    pub(crate) gate: Arc<tokio::sync::Semaphore>,
}

impl Pack for GatedTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            gate.acquire()
                .await
                .expect("the gate semaphore is never closed")
                .forget();
            Ok(ToolOutput::trusted("opened"))
        })
    }
}
