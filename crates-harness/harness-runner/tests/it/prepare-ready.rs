//! Readiness at preparation: the Harness waits for the `ready` of each of
//! the run's Packs before the run's snapshot, asking each one before any
//! answers, so a Pack still starting has its tools in the run once it is
//! ready, a Pack whose `ready` fails is unavailable to that run and
//! offering it raises its reason, a run waits on a Pack its prompt does
//! not declare, whatever the Pack's vendor, a built-in Pack with no tools
//! still reaches the prompt's Lua, a cancel during the wait ends the run
//! as canceled in both the report and the record, even when the run's
//! first step would refuse it, a cancel that lands while a refusal is
//! recorded
//! leaves the report holding what the record holds, and a Pack that keeps
//! the default `ready` serves as before.

use super::*;

use std::time::Duration;

use futures_util::FutureExt as _;
use runvil_plugin::PackFactory;
use tokio::sync::{Notify, watch};

use crate::support::hooked_end_recorder;

/// How long a test waits for a run before it fails.
const PATIENCE: Duration = Duration::from_secs(10);

/// Where a [`Starting`] Pack's startup stands; the test moves it.
#[derive(Clone, Copy)]
enum Phase {
    Starting,
    Ready,
    Failed(&'static str),
}

/// The startup a test drives for one [`Starting`] Pack.
struct Startup {
    phase: watch::Receiver<Phase>,
    /// Notified when the Harness first polls the Pack's `ready`.
    asked: Notify,
    /// Number of times `Pack::tools()` was called.
    tools_calls: std::sync::atomic::AtomicUsize,
}

/// One [`Starting`] Pack's sender that moves its startup, beside the
/// startup it shares.
type StartupHandle = (watch::Sender<Phase>, Arc<Startup>);

/// The fixture Pack `slow`: the echo tool, offered once its startup
/// leaves [`Phase::Starting`], ready or failed, so only the Harness keeps
/// a failed one's tool out of a run. Every run of a Host that installed
/// it holds it, as every run holds [`SLOWER`].
const SLOW: &str = "runvil/slow";

/// The fixture Pack `slow` of another vendor, which a Host installs in
/// the place of [`SLOW`].
const OTHER_SLOW: &str = "tests/slow";

/// A second [`Starting`] Pack, of another vendor, beside [`SLOW`].
const SLOWER: &str = "tests/slower";

/// A prompt declaring `slow` and calling its tool once by id.
const CALLS_SLOW: &str = "---\nname: calls-slow\ndescription: d\nrunvil: 0\n\
    uses:\n  - slow\n---\n\n\
    ## Only\n\n```lua\nreturn tools.call('slow/echo', { value = 'hi' })\n```\n";

/// A prompt declaring `slow` and calling nothing.
const DECLARES_SLOW: &str = "---\nname: declares-slow\ndescription: d\nrunvil: 0\n\
    uses:\n  - slow\n---\n\n## Only\n\n```lua\nreturn 'ran'\n```\n";

/// A Pack-free prompt returning how many undeclared tools the run
/// offers.
const COUNTS_OFFERED: &str = "---\nname: counts\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\n\
    local count = 0\n\
    for _, pack in ipairs(tools.packs.extras()) do count = count + #pack.tools end\n\
    return count .. ' offered'\n```\n";

/// A Pack whose tools wait on the test's [`Startup`].
struct Starting {
    echo: Arc<dyn Pack>,
    startup: Arc<Startup>,
}

/// The factory of a [`Starting`] Pack over `startup`, which the test
/// drives.
fn starting(startup: Arc<Startup>) -> impl PackFactory {
    move |name: &PackId| -> Result<Arc<dyn Pack>, Error> {
        Ok(Arc::new(Starting {
            echo: new_echo(name)?,
            startup: Arc::clone(&startup),
        }))
    }
}

impl Pack for Starting {
    fn tools(&self) -> Vec<ToolDescriptor> {
        self.startup
            .tools_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match *self.startup.phase.borrow() {
            Phase::Starting => Vec::new(),
            Phase::Ready | Phase::Failed(_) => self.echo.tools(),
        }
    }

    fn ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        let mut phase = self.startup.phase.clone();
        Box::pin(async move {
            self.startup.asked.notify_one();
            let settled = *phase
                .wait_for(|phase| !matches!(phase, Phase::Starting))
                .await
                .map_err(|_closed| {
                    Error::from_text(
                        ErrorCode::ToolOther,
                        "the test dropped the fixture's startup",
                    )
                })?;
            match settled {
                Phase::Failed(reason) => Err(Error::from_text(ErrorCode::ToolOther, reason)),
                Phase::Starting | Phase::Ready => Ok(()),
            }
        })
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        self.echo.call(cx, args)
    }
}

/// A Host that installed a [`Starting`] Pack for each of `fqns`, in order,
/// every startup standing at `phase`, beside each Pack's handle in `fqns`
/// order.
fn starting_host(fqns: &[&'static str], phase: Phase) -> (Arc<Host>, Vec<StartupHandle>) {
    let mut packs = registry(&[]);
    let mut handles = Vec::new();
    for &fqn in fqns {
        let (moves, watched) = watch::channel(phase);
        let startup = Arc::new(Startup {
            phase: watched,
            asked: Notify::new(),
            tools_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        packs
            .insert(PackInfo::new(fqn), starting(Arc::clone(&startup)))
            .unwrap();
        handles.push((moves, startup));
    }
    (host_over(packs), handles)
}

/// A Host that installed [`SLOW`], whose startup stands at `phase`, beside
/// the sender that moves it and the startup the Pack shares.
fn slow_host(phase: Phase) -> (Arc<Host>, watch::Sender<Phase>, Arc<Startup>) {
    slow_host_of(SLOW, phase)
}

/// A Host that installed the one [`Starting`] Pack `fqn`, whose startup
/// stands at `phase`, beside the sender that moves it and the startup the
/// Pack shares.
fn slow_host_of(
    fqn: &'static str,
    phase: Phase,
) -> (Arc<Host>, watch::Sender<Phase>, Arc<Startup>) {
    let (host, mut handles) = starting_host(&[fqn], phase);
    let (moves, startup) = handles.pop().unwrap();
    (host, moves, startup)
}

#[tokio::test]
async fn a_pack_whose_ready_resolves_late_has_its_tools_in_the_run() {
    let (host, moves, startup) = slow_host(Phase::Starting);
    let recorder = recorder();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(report_of(CALLS_SLOW, host, setup_over(&recorder)), async {
            startup.asked.notified().await;
            moves.send(Phase::Ready).unwrap();
        })
    })
    .await
    .expect("the Harness waits on the Pack's ready");
    assert_eq!(
        completed(report.result),
        "hi",
        "the snapshot after the wait offers the Pack's tool"
    );
}

#[tokio::test]
async fn every_starting_pack_is_asked_to_be_ready_before_any_of_them_answers() {
    let (host, handles) = starting_host(&[SLOW, SLOWER], Phase::Starting);
    let recorder = recorder();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(
            report_of(COUNTS_OFFERED, host, setup_over(&recorder)),
            async {
                for (_, startup) in &handles {
                    startup.asked.notified().await;
                }
                for (moves, _) in &handles {
                    moves.send(Phase::Ready).unwrap();
                }
            }
        )
    })
    .await
    .expect(
        "the Harness asks both Packs before either is ready, so neither waits behind the other",
    );
    assert_eq!(
        completed(report.result),
        "2 offered",
        "both Packs' tools reach the run once both are ready"
    );
}

#[tokio::test]
async fn a_declared_pack_whose_ready_fails_refuses_the_run_naming_its_reason() {
    let reason = "the fixture server refused the handshake";
    let (host, _moves, _startup) = slow_host(Phase::Failed(reason));
    let recorder = recorder();
    let (run_id, result) = prepare_and_drive(DECLARES_SLOW, host, setup_over(&recorder)).await;
    assert_eq!(
        recorder.result(run_id).as_ref(),
        Some(&result),
        "the recorder holds the refusal as the run's failure"
    );
    let notice = refusal(result);
    assert!(
        notice.contains(&format!("- slow is unavailable: {reason}")),
        "the notice names the Pack and its ready failure: {notice}"
    );
}

#[tokio::test]
async fn an_undeclared_pack_whose_ready_fails_leaves_the_run_going_without_its_tools() {
    for fqn in [SLOW, OTHER_SLOW] {
        let (host, _moves, _startup) =
            slow_host_of(fqn, Phase::Failed("the fixture server is down"));
        assert_eq!(
            completed(drive_over(COUNTS_OFFERED, host).await),
            "0 offered",
            "the failed {fqn}'s listed tool stays out of the run's offering"
        );
    }
}

#[tokio::test]
async fn an_undeclared_pack_whose_ready_fails_raises_its_reason_when_the_prompt_offers_it() {
    let offers_slow = "---\nname: offers-slow\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\ntools.offer('slow')\nreturn 'offered'\n```\n";
    for fqn in [SLOW, OTHER_SLOW] {
        let (host, _moves, _startup) =
            slow_host_of(fqn, Phase::Failed("the fixture server is down"));
        let message = drive_over(offers_slow, host)
            .await
            .expect_err("offering an unavailable Pack fails the run")
            .located_message();
        assert!(
            message.contains(
                "tools.offer: the slow Pack is unavailable in this run: \
                 the fixture server is down"
            ),
            "the failure names the Pack and the ready failure of {fqn}: {message}"
        );
    }
}

#[tokio::test]
async fn an_undeclared_pack_of_another_vendor_that_starts_late_has_its_tools_in_the_run() {
    let (host, moves, startup) = slow_host_of(OTHER_SLOW, Phase::Starting);
    let recorder = recorder();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(
            report_of(COUNTS_OFFERED, host, setup_over(&recorder)),
            async {
                startup.asked.notified().await;
                moves.send(Phase::Ready).unwrap();
            }
        )
    })
    .await
    .expect("the Harness waits on the ready of a Pack the prompt does not declare");
    assert_eq!(
        completed(report.result),
        "1 offered",
        "the snapshot after the wait offers the undeclared Pack's tool"
    );
}

#[tokio::test]
async fn a_cancel_while_an_undeclared_pack_of_another_vendor_is_still_starting_ends_the_run_canceled()
 {
    let (host, _moves, startup) = slow_host_of(OTHER_SLOW, Phase::Starting);
    let recorder = recorder();
    let harness = launch(host, COUNTS_OFFERED, setup_over(&recorder));
    let control = harness.control();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(harness.run(), async {
            startup.asked.notified().await;
            control.cancel();
        })
    })
    .await
    .expect("the cancel ends the wait on a Pack the prompt does not declare");

    let report = report.expect("a canceled run is reported");
    crate::support::assert_canceled(&report.result);
    assert_eq!(
        recorder.result(report.run_id),
        Some(report.result),
        "the recorder holds the cancel"
    );
}

#[tokio::test]
async fn an_undeclared_builtin_with_no_tools_has_an_object_the_prompt_can_offer() {
    let reads_stub = "---\nname: reads-stub\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\n\
        local stub = tools.packs.get('subagents')\n\
        tools.offer('subagents')\n\
        return stub.name .. ':' .. #stub.tools\n```\n";
    assert_eq!(
        completed(drive_over(reads_stub, bare_host()).await),
        "subagents:0",
        "every Host installs the stub and every run makes it, so Lua sees it and offers it"
    );
}

#[tokio::test]
async fn a_cancel_while_a_declared_pack_is_still_starting_ends_the_run_canceled_in_report_and_record()
 {
    let (host, _moves, startup) = slow_host(Phase::Starting);
    let recorder = recorder();
    let harness = launch(host, CALLS_SLOW, setup_over(&recorder));
    let control = harness.control();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(harness.run(), async {
            startup.asked.notified().await;
            control.cancel();
        })
    })
    .await
    .expect("the cancel ends the wait");

    let report = report.expect("a canceled run is reported");
    crate::support::assert_canceled(&report.result);
    assert_eq!(
        recorder.result(report.run_id),
        Some(report.result),
        "the recorder holds the cancel, not a refusal of the unready Pack"
    );
}

#[tokio::test]
async fn a_refusal_after_a_cancel_cut_the_wait_short_ends_the_run_canceled_with_no_run_events() {
    let (host, _moves, startup) = slow_host(Phase::Starting);
    let recorder = recorder();
    let declares_slow_and_web = "---\nname: slow-and-web\ndescription: d\nrunvil: 0\n\
        uses:\n  - slow\n  - web\n---\n\n## Only\n\nDone.\n";
    let harness = launch(host, declares_slow_and_web, setup_over(&recorder));
    let control = harness.control();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(harness.run(), async {
            startup.asked.notified().await;
            control.cancel();
        })
    })
    .await
    .expect("the cancel ends the wait");

    let report = report.expect("a canceled run is reported");
    assert!(
        report.result.as_ref().is_err_and(Error::is_canceled),
        "the missing web Pack would refuse the run, but the cancel came first: {:?}",
        report.result
    );
    let run_id = report.run_id;
    assert_eq!(recorder.result(run_id), Some(report.result));
    assert_no_records(&recorder, run_id);
}

#[tokio::test]
async fn a_cancel_that_lands_while_a_refusal_is_recorded_leaves_the_report_holding_the_recorded_failure()
 {
    let inner = recorder();
    let (recorder, slot) = hooked_end_recorder(&inner, |control| {
        control.cancel();
    });
    let setup = RunSetup::new(
        recorder,
        Arc::new(ScriptedBroker::replying()),
        Arc::new(Unused),
    );
    let harness = launch(bare_host(), NEEDS_WEB, setup);
    slot.set(harness.control()).unwrap();

    let report = tokio::time::timeout(PATIENCE, harness.run())
        .await
        .expect("a refused run ends at once")
        .expect("a refused run is reported");
    let run_id = report.run_id;
    assert_eq!(
        report.result.as_ref().map_err(|error| error.code),
        Err(ErrorCode::RequirementsUnmet),
        "the refusal was decided before the cancel landed"
    );
    assert_eq!(
        inner.result(run_id),
        Some(report.result),
        "the recorder holds the report's result"
    );
}

#[tokio::test]
async fn a_pack_that_keeps_the_default_ready_is_ready_at_once_and_serves_the_run() {
    let echo = new_echo(&PackId::parse("tools").unwrap()).unwrap();
    assert!(
        matches!(echo.ready().now_or_never(), Some(Ok(()))),
        "the default ready resolves Ok on its first poll"
    );
    assert_eq!(
        completed(drive_over(CALLS_ECHO, building(TOOLS)).await),
        "hi",
        "its tools reach the run as before"
    );
}

#[derive(Debug)]
struct RefusingAcquireVfs;

impl runvil_engine::vfs::Vfs for RefusingAcquireVfs {
    fn acquire(
        &mut self,
        _ctx: &runvil_engine::vfs::AcquireContext,
    ) -> Result<Box<dyn runvil_engine::vfs::VfsAccess>, runvil_engine::vfs::VfsError> {
        Err(runvil_engine::vfs::VfsError::PermissionDenied {
            path: "/".to_owned(),
            reason: "acquire refused".to_owned(),
        })
    }

    fn release(
        &mut self,
        _id: runvil_engine::vfs::ExecId,
    ) -> Result<(), runvil_engine::vfs::VfsError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_cancel_during_ready_skips_tools_records_nothing_and_keeps_early_sends_unread() {
    let (host, _moves, startup) = slow_host(Phase::Starting);
    let recorder = recorder();
    let harness = launch(host, CALLS_SLOW, setup_over(&recorder));
    let control = harness.control();
    assert!(control.send("early".to_owned()));
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(harness.run(), async {
            startup.asked.notified().await;
            control.cancel();
        })
    })
    .await
    .expect("the cancel ends the wait");

    let report = report.expect("a canceled run is reported");
    crate::support::assert_canceled(&report.result);
    assert_eq!(recorder.result(report.run_id), Some(report.result));
    assert_no_records(&recorder, report.run_id);
    assert_eq!(report.unread, ["early"]);
    assert_eq!(
        startup
            .tools_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "tools() must not run on unready packs after cancel"
    );
}

#[tokio::test]
async fn a_cancel_during_ready_with_failing_vfs_acquire_stays_canceled() {
    let (host, _moves, startup) = slow_host(Phase::Starting);
    let recorder = recorder();
    let vfs = runvil_engine::vfs::VfsRef::builder()
        .mount("/", RefusingAcquireVfs)
        .build();
    let setup = setup_over(&recorder).vfs(vfs);
    let harness = launch(host, CALLS_SLOW, setup);
    let control = harness.control();
    let (report, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(harness.run(), async {
            startup.asked.notified().await;
            control.cancel();
        })
    })
    .await
    .expect("the cancel ends the wait");

    let report = report.expect("a canceled run is reported");
    crate::support::assert_canceled(&report.result);
    assert_eq!(recorder.result(report.run_id), Some(report.result));
    assert_no_records(&recorder, report.run_id);
}
