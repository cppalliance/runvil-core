//! Run preparation through `Harness::run`: a prompt whose requirements
//! the environment cannot meet is prepared, and its run's first step ends
//! it with the Engine's own notice and no record before its end; a
//! recorder that refuses the run's first record fails the run naming it;
//! each run's begin draws a fresh seed, unless its setup gives one, and
//! reads its start from the timer of its setup, both handed to the
//! recorder, so two runs on one
//! Host each start at their own clock; the setup's limits reach
//! the prepared run; a setup built in one chain holds each value its
//! methods set; each run starts with an empty store, which shares no
//! file with the setup's filesystem; each run makes its own instance of
//! each of its Packs and drops it by the time `Harness::run` returns,
//! handing its Plugin the Pack FQN and resources; and the run's tool
//! performer sends a `ToolCall` effect to the Pack its id names. The
//! setup's arguments reaching the prepared run sit in the `args` child
//! module, a Pack's prelude reaching the prepared run sits in the
//! `prelude` child module, the wait for each Pack to be ready sits in the
//! `ready` child module, and the built-in `runvil/user`, which only a run
//! with a user holds, sits in the `user` child module.

use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness_runner::performers::Timer;
use harness_runner::recorder::{MemoryRecorder, RecordKind, RunId};
use harness_runner::{Harness, Host, RunReport, RunSetup};
use runvil_context::InferenceResponse;
use runvil_engine::vfs::{Origin, VfsRef};
use runvil_engine::{RunLimits, RunSeed};
use runvil_plugin_sdk::{self as sdk, Pack, ToolInfo, ToolOutput};
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact, Timestamp, ToolCall};
use serde_json::{Value, json};

use crate::harness::launch;
use crate::scripted::{MODEL, ScriptedBroker};
use crate::support::{FailingRecorder, Unused, bare_host, parsed};

#[path = "prepare-args.rs"]
mod args;
#[path = "prepare-prelude.rs"]
mod prelude;
#[path = "prepare-ready.rs"]
mod ready;
#[path = "prepare-user.rs"]
mod user;

/// A prompt declaring `web` as a required Pack that no
/// Host here installs.
const NEEDS_WEB: &str = "---\nname: needs-web\ndescription: d\nrunvil: 0\n\
    uses:\n  - web\n---\n\n## Only\n\nDone.\n";

/// A Pack-free prompt whose one section returns a constant.
const PLAIN: &str = "---\nname: plain\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\nreturn 'plain'\n```\n";

/// A prompt declaring the fixture Pack and calling its tool once by id.
const CALLS_ECHO: &str = "---\nname: calls-echo\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/tools\n---\n\n\
    ## Only\n\n```lua\nreturn tools.call('tools/echo', { value = 'hi' })\n```\n";

/// An empty in-memory recorder.
fn recorder() -> Arc<MemoryRecorder> {
    Arc::new(MemoryRecorder::new())
}

/// Asserts the recorder holds no record for `run_id`: a run that failed
/// preparation, or that its first step refused, records nothing before
/// its end.
#[track_caller]
fn assert_no_records(recorder: &MemoryRecorder, run_id: RunId) {
    let records = recorder.records(run_id);
    assert!(
        records.is_empty(),
        "a run that never started records nothing: {records:?}"
    );
}

/// The setup of a run recorded through `recorder` and served by the
/// scripted broker. It selects no model, so the run binds the broker's
/// one model, and it holds an empty memory filesystem and a timer whose
/// sleep no test here reaches.
pub(crate) fn setup_over(recorder: &Arc<MemoryRecorder>) -> RunSetup {
    RunSetup::new(
        recorder.clone(),
        Arc::new(ScriptedBroker::replying()),
        Arc::new(Unused),
    )
}

/// Runs `source` with `setup` on `host`, and returns the run's report.
pub(crate) async fn report_of(source: &str, host: Arc<Host>, setup: RunSetup) -> RunReport {
    launch(host, source, setup)
        .run()
        .await
        .expect("the run is reported")
}

/// The run a preparation failure names in its `Run` fact.
pub(crate) fn run_of(error: &Error) -> RunId {
    RunId::from_raw(
        error
            .facts
            .get(&ErrorFact::Run)
            .and_then(Value::as_i64)
            .expect("a preparation failure names its run"),
    )
}

/// The fixture Pack `tools`: one tool, `tools/echo`, echoing its
/// `value` argument as trusted text.
const TOOLS: sdk::PackInfo = sdk::PackInfo::new("tests/tools");

pub(crate) struct Echo;
impl Pack for Echo {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![ToolInfo::new(
            "echo",
            "Echo the value argument.",
            json!({"type": "object", "properties": {"value": {"type": "string"}}}),
        )]
    }
    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            let args: Value = serde_json::from_str(cx.arguments()).unwrap();
            let value = args.get("value").and_then(Value::as_str).ok_or_else(|| {
                sdk::ToolError::new(sdk::ToolErrorKind::Other, "echo: missing `value`")
            })?;
            Ok(ToolOutput::trusted(value.to_owned()))
        })
    }
}

macro_rules! echo_host {
    ($($info:expr),+ $(,)?) => {
        echo_host!(finder = std::sync::Arc::new(harness_runner::PromptSet::new()); $($info),+)
    };
    (finder = $finder:expr; $($info:expr),+ $(,)?) => {{
        use runvil_plugin_sdk as sdk;
        struct EchoPlugin;
        impl sdk::Plugin for EchoPlugin {
            const NAME: &'static str = "echo";
            const VERSION: &'static str = "1";
            const PACKS: &'static [sdk::PackInfo] = &[$($info),+];
            fn load(_: &str) -> Result<Self,sdk::Refusal> { Ok(Self) }
            fn tools(&self, _: &str) -> Vec<sdk::ToolInfo> { sdk::Pack::tools(&$crate::prepare::Echo) }
            fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>,sdk::Refusal> { Ok(Box::new($crate::prepare::Echo)) }
        }
        harness_runner::Host::builder($finder).with_plugin(sdk::entry::<EchoPlugin>).build()
    }};
}
pub(crate) use echo_host;

/// The wall clock now, as the `Timestamp` that `RunMeta::started_at`
/// holds.
fn wall_clock_now() -> Timestamp {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Timestamp::from_unix_millis(i64::try_from(elapsed.as_millis()).unwrap())
}

/// The final text of a completed run.
fn completed(result: Result<String, Error>) -> String {
    result.expect("the run completes")
}

#[tokio::test]
async fn an_unmet_requirement_ends_the_prepared_run_as_failed_with_the_engines_notice() {
    let recorder = recorder();
    let (run_id, result) = prepare_and_drive(NEEDS_WEB, bare_host(), setup_over(&recorder)).await;

    assert_eq!(
        recorder.result(run_id),
        Some(result.clone()),
        "the recorder holds the refusal as the run's failure"
    );
    assert_eq!(
        refusal(result),
        "the environment cannot satisfy this prompt:\n\
         - missing required Pack: web (at prompt:5)",
        "the failure is the engine's notice, verbatim, on the `uses:` line"
    );
    assert_no_records(&recorder, run_id);
}

#[tokio::test]
async fn a_refused_first_record_fails_the_run_as_a_recorder_failure_naming_the_run() {
    let refusing = Arc::new(FailingRecorder::refusing_appends());
    let setup = RunSetup::new(
        refusing.clone(),
        Arc::new(ScriptedBroker::replying()),
        Arc::new(Unused),
    );
    let error = launch(bare_host(), PLAIN, setup)
        .run()
        .await
        .expect_err("the run's first record is refused");
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert_eq!(
        error.message,
        "the run could not be recorded: the run recorder failed: the disk is full"
    );
    assert_eq!(run_of(&error), RunId::from_raw(1));
    assert_eq!(
        refusing.inner().result(RunId::from_raw(1)),
        None,
        "a refused run is not recorded to its end"
    );
}

#[tokio::test]
async fn two_runs_draw_different_seeds_and_both_begin_at_the_recorder_at_the_wall_clock() {
    let recorder = recorder();
    let before = wall_clock_now();
    let first = report_of(PLAIN, bare_host(), setup_over(&recorder)).await;
    let second = report_of(PLAIN, bare_host(), setup_over(&recorder)).await;
    let after = wall_clock_now();

    assert_ne!(
        first.run_id, second.run_id,
        "each run begins its own record"
    );
    let first_meta = recorder
        .meta(first.run_id)
        .expect("the recorder began the run");
    let second_meta = recorder
        .meta(second.run_id)
        .expect("the recorder began the run");
    assert_ne!(
        first_meta.seed, second_meta.seed,
        "each run draws its own seed"
    );
    assert!(
        first_meta.started_at <= second_meta.started_at,
        "each run reads the clock as it begins: {first_meta:?} then {second_meta:?}"
    );
    for meta in [&first_meta, &second_meta] {
        assert!(
            (before..=after).contains(&meta.started_at),
            "the start is the wall clock at the begin: {} not in {before}..={after}",
            meta.started_at
        );
    }
}

#[tokio::test]
async fn a_run_given_a_seed_begins_with_that_seed() {
    let draws = "---\nname: draws\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\n\
        return tostring(math.random(0)) .. '|' .. tostring(math.random(0)) .. '|' .. tostring(math.random(0))\n\
        ```\n";
    let recorder = recorder();
    let seed = RunSeed::from_bytes([7; 32]);
    let first = report_of(draws, bare_host(), setup_over(&recorder).seed(seed)).await;
    let second = report_of(draws, bare_host(), setup_over(&recorder).seed(seed)).await;
    let other = report_of(
        draws,
        bare_host(),
        setup_over(&recorder).seed(RunSeed::from_bytes([8; 32])),
    )
    .await;

    let meta = recorder
        .meta(first.run_id)
        .expect("the recorder began the run");
    assert_eq!(meta.seed, seed, "the run begins with the seed of its setup");
    let first_draws = first.result.expect("the first run succeeded");
    let second_draws = second.result.expect("the second run succeeded");
    let other_draws = other.result.expect("the other run succeeded");
    assert_eq!(first_draws, second_draws);
    assert_ne!(first_draws, other_draws);
}

/// A Host's clock that always reads one instant; no test here reaches
/// its sleep.
struct PinnedClock(Timestamp);

impl Timer for PinnedClock {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        unreachable!("no test here issues a Timer effect")
    }

    fn now(&self) -> Timestamp {
        self.0
    }
}

/// The setup of [`setup_over`] with a clock pinned at `instant` as its
/// timer.
fn pinned_setup(recorder: &Arc<MemoryRecorder>, instant: Timestamp) -> RunSetup {
    {
        let mut setup = setup_over(recorder);
        setup.timer = Arc::new(PinnedClock(instant));
        setup
    }
}

#[tokio::test]
async fn a_pinned_timer_stamps_the_runs_start() {
    let recorder = recorder();
    let pinned = Timestamp::from_unix_millis(1_700_000_000_000);
    let report = report_of(PLAIN, bare_host(), pinned_setup(&recorder, pinned)).await;
    assert_eq!(completed(report.result), "plain");
    let meta = recorder
        .meta(report.run_id)
        .expect("the recorder began the run");
    assert_eq!(
        meta.started_at, pinned,
        "the run starts at the clock of its setup"
    );
}

#[tokio::test]
async fn two_runs_on_one_host_each_start_at_the_clock_of_their_own_setup() {
    let recorder = recorder();
    let host = bare_host();
    for millis in [1_700_000_000_000, 1_800_000_000_000] {
        let pinned = Timestamp::from_unix_millis(millis);
        let report = Harness::new(
            Arc::clone(&host),
            parsed(PLAIN),
            pinned_setup(&recorder, pinned),
        )
        .run()
        .await
        .expect("the run is reported");
        let meta = recorder
            .meta(report.run_id)
            .expect("the recorder began the run");
        assert_eq!(
            meta.started_at, pinned,
            "each run on the one Host starts at the clock of its own setup"
        );
    }
}

/// A prompt declaring the fixture Pack whose one section loops over a
/// model that calls the echo tool every round, and returns how the loop
/// ended.
const LOOPS_ON_ECHO: &str = "---\nname: loops\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/tools\n---\n\n\
    ## Only\n\n```lua\n\
    tools.offer('tools/echo')\ncontext:user('go')\n\
    local ok, err = pcall(models.loop)\nreturn tostring(ok) .. '|' .. err.kind\n```\n";

#[tokio::test]
async fn the_setups_limits_reach_the_run() {
    let broker = ScriptedBroker::new(|call, _messages| {
        Box::pin(async move {
            let echo = ToolCall::from_parts(
                format!("call_{call}"),
                "tools_echo",
                json!({ "value": "hi" }),
            )?;
            InferenceResponse::tool_calls(MODEL, vec![echo])
        })
    });
    let rounds = broker.rounds();
    let mut limits = RunLimits::default();
    limits.tool_iterations_ceiling = NonZeroU32::new(2).expect("2 is non-zero");
    let setup = RunSetup::new(recorder(), Arc::new(broker), Arc::new(Unused)).limits(limits);

    let report = report_of(LOOPS_ON_ECHO, echo_host!(TOOLS), setup).await;
    assert_eq!(completed(report.result), "false|tool_loop_exhausted");
    assert_eq!(
        rounds.lock().unwrap().len(),
        2,
        "the setup's ceiling ends the loop after two rounds"
    );
}

#[test]
fn a_setup_built_in_one_chain_holds_each_value_its_methods_set() {
    let vfs = VfsRef::default();
    let mut limits = RunLimits::default();
    limits.tool_iterations_ceiling = NonZeroU32::new(2).expect("2 is non-zero");
    let cap = NonZeroUsize::new(3).expect("3 is non-zero");
    let picked = runvil_types::ModelId::new("test", "picked").expect("valid model id");
    let setup = setup_over(&recorder())
        .vfs(vfs)
        .selected_model(picked.clone())
        .args(r#"{"name":"Ada"}"#)
        .limits(limits)
        .max_tool_calls_in_flight(cap)
        .has_user(true);

    assert_eq!(setup.selected_model, Some(picked));
    assert_eq!(setup.args, r#"{"name":"Ada"}"#);
    assert_eq!(setup.limits, limits);
    assert_eq!(setup.max_tool_calls_in_flight, cap);
    assert!(setup.has_user);
    assert_eq!(
        setup.file_source(),
        harness_runner::FileSource::CallerManaged
    );
    assert!(setup.private_memory().is_none());
}

/// A prompt that asks whether its store holds `a.md`, writes it, asks
/// again, and returns both answers.
const ASKS_AROUND_A_WRITE: &str = "---\nname: asks\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\n\
    local before = store.exists('a.md')\n\
    store.write('a.md', 'kept')\n\
    return tostring(before) .. '|' .. tostring(store.exists('a.md'))\n```\n";

#[tokio::test]
async fn two_runs_over_one_setup_filesystem_each_start_with_an_empty_store() {
    let recorder = recorder();
    let vfs = VfsRef::default();
    for run in 1..=2 {
        let setup = setup_over(&recorder).vfs(vfs.clone());
        let report = report_of(ASKS_AROUND_A_WRITE, bare_host(), setup).await;
        assert_eq!(
            completed(report.result),
            "false|true",
            "run {run} starts without `a.md` and holds the one it wrote"
        );
    }
}

/// A prompt that writes `report.md` to its store and returns whether the
/// store holds `paper.md`.
const STORES_A_REPORT: &str = "---\nname: stores-report\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\n\
    store.write('report.md', 'stored')\n\
    return tostring(store.exists('paper.md'))\n```\n";

#[tokio::test]
async fn the_setups_filesystem_and_the_runs_store_share_no_file() {
    let vfs = VfsRef::default();
    let files = vfs.acquire(Origin::new("prepare test")).unwrap();
    files.write("/paper.md", b"# Paper").unwrap();
    drop(files);

    let setup = setup_over(&recorder()).vfs(vfs.clone());
    let report = report_of(STORES_A_REPORT, bare_host(), setup).await;
    assert_eq!(
        completed(report.result),
        "false",
        "the store holds no file the Host put in the setup's filesystem"
    );

    let files = vfs.acquire(Origin::new("prepare test")).unwrap();
    let names: Vec<String> = files
        .list("/")
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        names,
        ["paper.md"],
        "the setup's filesystem holds the Host's file and no file the store wrote"
    );
}

#[tokio::test]
async fn a_prepared_run_drives_to_its_end_and_the_recorder_holds_its_result() {
    let recorder = recorder();
    let (run_id, result) = prepare_and_drive(PLAIN, bare_host(), setup_over(&recorder)).await;
    assert_eq!(completed(result.clone()), "plain");
    assert_eq!(
        recorder.result(run_id),
        Some(result),
        "the loop ends the run the Harness began"
    );
}

/// Runs `source` with `setup` on `host`, returning the run's id at the
/// recorder beside its result.
pub(crate) async fn prepare_and_drive(
    source: &str,
    host: Arc<Host>,
    setup: RunSetup,
) -> (RunId, Result<String, Error>) {
    let report = report_of(source, host, setup).await;
    (report.run_id, report.result)
}

/// Runs `source` on `host` and returns the run's result.
pub(crate) async fn drive_over(source: &str, host: Arc<Host>) -> Result<String, Error> {
    prepare_and_drive(source, host, setup_over(&recorder()))
        .await
        .1
}

/// The located notice of a run its first step refused, after asserting
/// that the run ended with a `RequirementsUnmet` failure.
#[track_caller]
pub(crate) fn refusal(result: Result<String, Error>) -> String {
    match result {
        Err(error) if error.code == ErrorCode::RequirementsUnmet => error.located_message(),
        other => panic!("the run's first step refuses it: {other:?}"),
    }
}

/// How many [`Counted`] instances a Plugin made, and how many dropped.
#[derive(Default)]
struct Counts {
    inputs: Mutex<Vec<(String, String)>>,
    made: AtomicUsize,
    dropped: AtomicUsize,
}

/// An echo Pack instance that counts its drop in the [`Counts`] it
/// shares with its Plugin.
struct Counted {
    counts: Arc<Counts>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.counts.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl Pack for Counted {
    fn tools(&self) -> Vec<ToolInfo> {
        Echo.tools()
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        Echo.call(cx)
    }
}

struct Counting(Arc<Counts>);
thread_local! { static COUNTS: std::cell::Cell<Option<Arc<Counts>>> = const { std::cell::Cell::new(None) }; }
impl sdk::Plugin for Counting {
    const NAME: &'static str = "counting";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[TOOLS];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self(COUNTS.take().unwrap()))
    }
    fn tools(&self, _: &str) -> Vec<ToolInfo> {
        Echo.tools()
    }
    fn new_pack(&self, name: &str, resources: &str) -> Result<Box<dyn Pack>, sdk::Refusal> {
        self.0
            .inputs
            .lock()
            .unwrap()
            .push((name.to_owned(), resources.to_owned()));
        self.0.made.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Counted {
            counts: self.0.clone(),
        }))
    }
}
fn counting_host(counts: &Arc<Counts>) -> Arc<Host> {
    COUNTS.set(Some(counts.clone()));
    Host::builder(Arc::new(harness_runner::PromptSet::new()))
        .with_plugin(sdk::entry::<Counting>)
        .build()
}

#[tokio::test]
async fn each_run_makes_its_own_instance_and_drops_it_by_the_time_harness_run_returns() {
    let counts = Arc::new(Counts::default());
    let host = counting_host(&counts);
    assert_eq!(
        counts.made.load(Ordering::SeqCst),
        0,
        "installing the Pack makes no instance"
    );
    for runs in 1..=2 {
        let report = Harness::new(
            Arc::clone(&host),
            parsed(CALLS_ECHO),
            setup_over(&recorder()),
        )
        .run()
        .await
        .expect("the run is reported");
        assert_eq!(completed(report.result), "hi");
        assert_eq!(
            counts.made.load(Ordering::SeqCst),
            runs,
            "each run makes its own instance"
        );
        assert_eq!(
            counts.dropped.load(Ordering::SeqCst),
            runs,
            "the run's instance is dropped by the time Harness::run returns"
        );
    }
}

#[tokio::test]
async fn a_run_hands_the_plugin_its_pack_fqn_and_default_resources() {
    let counts = Arc::new(Counts::default());
    let report = report_of(CALLS_ECHO, counting_host(&counts), setup_over(&recorder())).await;
    assert_eq!(completed(report.result), "hi");
    assert_eq!(
        *counts.inputs.lock().unwrap(),
        [("tests/tools".to_owned(), "{}".to_owned())]
    );
}

#[tokio::test]
async fn the_tool_performer_sends_the_effect_to_the_pack_its_id_names() {
    assert_eq!(
        completed(drive_over(CALLS_ECHO, echo_host!(TOOLS)).await),
        "hi",
        "the ToolCall effect reached the echo tool"
    );
}

#[tokio::test]
async fn a_script_reaches_an_undeclared_runvil_packs_tool_by_full_id_without_its_prelude() {
    const EXTRA: sdk::PackInfo = sdk::PackInfo::new("runvil/extra").lua_prelude("extra = {}\n");
    let undeclared = "---\nname: undeclared\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\n\
        return tools.call('extra/echo', { value = 'hi' }) .. '|' .. type(extra)\n```\n";
    assert_eq!(
        completed(drive_over(undeclared, echo_host!(EXTRA)).await),
        "hi|nil",
        "the undeclared Pack's tool is in the catalog, and its prelude is not installed"
    );
}

#[tokio::test]
async fn a_script_reaches_an_undeclared_pack_of_another_vendor_by_full_id_without_its_prelude() {
    const KIT: sdk::PackInfo = sdk::PackInfo::new("tests/kit").lua_prelude("kit = {}\n");
    let undeclared = "---\nname: undeclared\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\n\
        local pack = tools.packs.get('kit')\n\
        return tools.call('kit/echo', { value = 'hi' }) .. '|' .. \
          tostring(pack.required) .. '|' .. type(kit)\n```\n";
    assert_eq!(
        completed(drive_over(undeclared, echo_host!(KIT)).await),
        "hi|false|nil",
        "tests/kit is in a run that does not declare it: its tool is in the catalog, it is \
         not required, and its prelude is not installed"
    );
}

#[tokio::test]
async fn a_bare_entry_another_vendor_answers_is_refused_naming_its_fqn() {
    let declares_bare = "---\nname: bare\ndescription: d\nrunvil: 0\n\
        uses:\n  - tools\n---\n\n## Only\n\nDone.\n";
    assert_eq!(
        refusal(drive_over(declares_bare, echo_host!(TOOLS)).await),
        "the environment cannot satisfy this prompt:\n\
         - tools is unavailable: tools means runvil/tools, which is not installed; \
         write tests/tools to use that Pack (at prompt:5)",
        "a bare id means the runvil Pack, which the Host lacks"
    );
}

#[tokio::test]
async fn the_packs_split_by_declaration_and_a_script_calls_an_extras_tool_object() {
    let offering = "---\nname: offering\ndescription: d\nrunvil: 0\n\
        uses:\n  - tests/tools\n---\n\n## Only\n\n```lua\n\
        local declared = tools.packs.get('tools')\n\
        local extras = tools.packs.extras()\n\
        local extra = extras[1].tools[1]\n\
        return tostring(declared.required) .. ':' .. declared.tools[1].id .. '|' .. \
          extras[1].name .. ':' .. extra.id .. '|' .. tools.call(extra, { value = 'hi' })\n```\n";
    let host = echo_host!(TOOLS, sdk::PackInfo::new("acme/extra"));
    assert_eq!(
        completed(drive_over(offering, host).await),
        "true:tools/echo|extra:extra/echo|hi",
        "the declared Pack is required, the undeclared one an extra whatever its vendor, \
         and its tool's object reaches its Pack"
    );
}
