//! The per-run Harness ([`Harness`], [`RunReport`]) and per-run setup
//! ([`RunSetup`], [`IntoShared`], [`HostSink`]), plus model resolution
//! and Engine `Run` preparation.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{Either, select};
use harness_plugin_loader::HostResources;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::Round;
use runvil_engine::model::{ModelCatalog, ModelId, ModelInfo, ModelRole};
use runvil_engine::vfs::VfsRef;
use runvil_engine::{Error, ErrorCode, ErrorFact, Prompt, Run, RunLimits, RunParams, RunSeed};
use runvil_plugin::{Pack, PackId};

use crate::effect_loop::{DriveError, RunControl, SendQueue, drive, finish_run, unreached};
use crate::host::Host;
use crate::packs::RunPacks;
use crate::performers::{Delta, InferenceBroker, Timer, panic_message};
use crate::recorder::{RunId, RunMeta, RunRecorder, StopAt};

/// The tool calls a run has in flight at once unless its setup says
/// otherwise.
const DEFAULT_MAX_TOOL_CALLS_IN_FLIGHT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(9);

/// A value that becomes a service that a run shares: the service itself,
/// an `Arc` of it, or an `Arc<dyn ..>` of its trait.
///
/// `D` is the trait of the service as a trait object: `dyn RunRecorder`,
/// `dyn InferenceBroker`, or `dyn Timer`. [`RunSetup::new`] takes each
/// service through this trait, so a Host passes a service in the form in
/// which it holds it:
///
/// - The service itself, such as `MemoryRecorder::new()`. It goes into a
///   new `Arc`.
/// - An `Arc` of the service, such as a clone of the handle that a Host
///   keeps to read its recorder after the run. That `Arc` is kept as it
///   is, so the Host and the run hold the same object.
/// - An `Arc<dyn ..>`, such as the broker that a function of the Host
///   picks at run time. That `Arc` is kept as it is.
///
/// A function of a Host takes a service in the same forms through a
/// parameter such as `impl IntoShared<dyn RunRecorder>`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be handed over as a shared `{D}`",
    label = "this is not a service of that kind",
    note = "pass a value that implements the trait of the service, an `Arc` of one, or an `Arc<dyn ..>` of that trait"
)]
pub trait IntoShared<D: ?Sized> {
    /// Returns the service inside the `Arc` through which a run shares
    /// it.
    fn into_shared(self) -> Arc<D>;
}

impl<T: RunRecorder + 'static> IntoShared<dyn RunRecorder> for T {
    fn into_shared(self) -> Arc<dyn RunRecorder> {
        Arc::new(self)
    }
}

impl<T: RunRecorder + 'static> IntoShared<dyn RunRecorder> for Arc<T> {
    fn into_shared(self) -> Arc<dyn RunRecorder> {
        self
    }
}

impl IntoShared<dyn RunRecorder> for Arc<dyn RunRecorder> {
    fn into_shared(self) -> Arc<dyn RunRecorder> {
        self
    }
}

impl<T: InferenceBroker + 'static> IntoShared<dyn InferenceBroker> for T {
    fn into_shared(self) -> Arc<dyn InferenceBroker> {
        Arc::new(self)
    }
}

impl<T: InferenceBroker + 'static> IntoShared<dyn InferenceBroker> for Arc<T> {
    fn into_shared(self) -> Arc<dyn InferenceBroker> {
        self
    }
}

impl IntoShared<dyn InferenceBroker> for Arc<dyn InferenceBroker> {
    fn into_shared(self) -> Arc<dyn InferenceBroker> {
        self
    }
}

impl<T: Timer + 'static> IntoShared<dyn Timer> for T {
    fn into_shared(self) -> Arc<dyn Timer> {
        Arc::new(self)
    }
}

impl<T: Timer + 'static> IntoShared<dyn Timer> for Arc<T> {
    fn into_shared(self) -> Arc<dyn Timer> {
        self
    }
}

impl IntoShared<dyn Timer> for Arc<dyn Timer> {
    fn into_shared(self) -> Arc<dyn Timer> {
        self
    }
}

/// A Host's callback for the live pieces of a section's own model rounds.
///
/// The Harness calls it with each piece and the round the piece belongs
/// to, in the order the broker produces the pieces, one call at a time,
/// from inside the future that drives the run. It passes every piece on,
/// and it neither buffers nor skips one. These rules bind the callback:
///
/// - **It returns at once.** It never waits, sleeps, or blocks.
/// - **It never calls into the Harness.** The Harness is not reentrant.
///   The callback must not call [`RunControl::send`],
///   [`RunControl::stop_round`], or
///   [`RunControl::cancel`], and it must not
///   start, poll, or drop a run. The Harness promises nothing about the
///   result of such a call.
/// - **A Host that reacts to a piece does so from its own code.** The
///   callback hands the piece to a channel, a flag, or a broadcast and
///   returns. The Host's own task then stops the round or cancels the
///   run, from outside the callback.
///
/// A Host that lags decides for itself what to do with the pieces it
/// gets: keep them, stop taking them, or ignore them. The finished reply,
/// which the recorder receives, is whole either way. A callback that
/// panics ends its round as a panic in a broker does: the Harness answers
/// the round `Dropped`.
pub type HostSink = Arc<dyn Fn(Round, Delta) + Send + Sync>;

/// Decorates each successfully created application Pack once, before
/// readiness. The Harness makes its built-ins directly.
pub type PackWrapper = Arc<dyn Fn(&PackId, Arc<dyn Pack>) -> Arc<dyn Pack> + Send + Sync>;

/// Everything one run gets on top of its Host. The launcher builds one
/// per run, and the Harness reads each field once and keeps it for the
/// run.
pub struct RunSetup {
    /// Where the run's history is written.
    pub recorder: Arc<dyn RunRecorder>,
    /// Lists the models and performs model rounds.
    pub broker: Arc<dyn InferenceBroker>,
    /// Stamps the run's start and performs the run's `Timer` effects.
    pub timer: Arc<dyn Timer>,
    /// The filesystem the run's tool calls work in. No store of the run is
    /// part of it: the Engine makes each run an empty store of its own,
    /// and one more for each prompt the run executes, which no setup fills
    /// and no report hands back.
    pub vfs: VfsRef,
    /// Per-execution replacement for the Host's resource defaults.
    pub resources: Option<HostResources>,
    /// Per-execution decorator, for example a recording session.
    pub pack_wrapper: Option<PackWrapper>,
    /// The model id the user selected, if any.
    pub selected_model: Option<ModelId>,
    /// Per-role model overrides mapped onto [`ModelRole`]. Any role omitted
    /// here inherits [`ModelRole::Default`].
    pub role_models: BTreeMap<ModelRole, ModelId>,
    /// The run's arguments: the text of one JSON object, which the run's
    /// first step checks against the prompt's `args` declaration.
    pub args: String,
    /// The run's resource limits.
    pub limits: RunLimits,
    /// The most tool calls in flight at once; the
    /// rest wait and start oldest first.
    pub max_tool_calls_in_flight: NonZeroUsize,
    /// A user answers the main chain's inbox, so the
    /// run holds `runvil/user`, which is unavailable
    /// otherwise.
    pub has_user: bool,
    /// The Host's callback for the live pieces of a section's own model
    /// rounds, when streaming is on for the run. It returns at once and
    /// never calls into the Harness: not `RunControl::send`, `stop_round`,
    /// or `cancel`, and not a call that starts, polls, or drops a run. A
    /// Host that reacts to a piece does so from its own code, outside the
    /// callback.
    pub streaming: Option<HostSink>,
    /// The seed of the run this one resumes, as `RunMeta` gave it to the
    /// recorder.
    /// `None` draws a new seed from the OS random source.
    pub seed: Option<RunSeed>,
    /// The stops of the run this one resumes, in the order its recorder
    /// noted them. The loop passes each of these stops to
    /// `RunRecorder::record_stop` again where it acts on it, and a Host
    /// that resumes the run holds each answer recorded after a stop until
    /// the loop has noted that stop; a stop the Host raises before then is
    /// noted as one more stop, unless the loop sees it at the check of one
    /// of these stops, where the two are one stop.
    pub stops: Vec<StopAt>,
}

impl RunSetup {
    /// A setup over `recorder`, `broker`, and `timer`, the three services
    /// a run waits on. Every other field starts
    /// empty or at its default: an empty memory filesystem, no selection,
    /// the empty object `{}` as its args, `RunLimits::default()`, at most
    /// 10 tool calls in flight, no user, no streaming, no seed, so the
    /// run draws its own, and no stops. Each of those
    /// fields has a method of its name that sets it and returns the
    /// setup.
    ///
    /// Each service is taken in the form in which the Host holds it, as
    /// [`IntoShared`] lists them: the service itself, which goes into a
    /// new `Arc`, or an `Arc` of it, which is kept as it is. So a Host
    /// that reads its recorder after the run keeps a handle and passes a
    /// clone of it, and the Host and the run hold the same recorder.
    #[must_use]
    pub fn new(
        recorder: impl IntoShared<dyn RunRecorder>,
        broker: impl IntoShared<dyn InferenceBroker>,
        timer: impl IntoShared<dyn Timer>,
    ) -> RunSetup {
        RunSetup {
            recorder: recorder.into_shared(),
            broker: broker.into_shared(),
            timer: timer.into_shared(),
            vfs: VfsRef::default(),
            resources: None,
            pack_wrapper: None,
            selected_model: None,
            role_models: BTreeMap::new(),
            args: "{}".to_owned(),
            limits: RunLimits::default(),
            max_tool_calls_in_flight: DEFAULT_MAX_TOOL_CALLS_IN_FLIGHT,
            has_user: false,
            streaming: None,
            seed: None,
            stops: Vec::new(),
        }
    }

    /// Replaces the Host's resources for this execution, even when empty.
    #[must_use]
    pub fn resources(mut self, resources: HostResources) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Sets the decorator for this execution's application Packs.
    #[must_use]
    pub fn pack_wrapper(mut self, wrapper: PackWrapper) -> Self {
        self.pack_wrapper = Some(wrapper);
        self
    }

    /// Sets the filesystem the run's tool calls work in.
    #[must_use]
    pub fn vfs(mut self, vfs: VfsRef) -> RunSetup {
        self.vfs = vfs;
        self
    }

    /// Sets the model id the user selected.
    #[must_use]
    pub fn selected_model(mut self, model: ModelId) -> RunSetup {
        self.selected_model = Some(model);
        self
    }

    /// Sets per-role model overrides mapped onto [`ModelRole`].
    #[must_use]
    pub fn role_models(mut self, role_models: BTreeMap<ModelRole, ModelId>) -> RunSetup {
        self.role_models = role_models;
        self
    }

    /// Sets the run's arguments: the text of one JSON object.
    #[must_use]
    pub fn args(mut self, args: impl Into<String>) -> RunSetup {
        self.args = args.into();
        self
    }

    /// Sets the run's resource limits.
    #[must_use]
    pub fn limits(mut self, limits: RunLimits) -> RunSetup {
        self.limits = limits;
        self
    }

    /// Sets the most tool calls in flight at once.
    #[must_use]
    pub fn max_tool_calls_in_flight(mut self, max: NonZeroUsize) -> RunSetup {
        self.max_tool_calls_in_flight = max;
        self
    }

    /// Sets whether a user answers the main chain's inbox (`true`), so the
    /// run holds `runvil/user`, or the run has no user (`false`).
    #[must_use]
    pub fn has_user(mut self, has_user: bool) -> RunSetup {
        self.has_user = has_user;
        self
    }

    /// Turns streaming on for the run: `sink` receives each live piece of
    /// a section's own model rounds, with its round.
    #[must_use]
    pub fn streaming(mut self, sink: impl Fn(Round, Delta) + Send + Sync + 'static) -> RunSetup {
        self.streaming = Some(Arc::new(sink));
        self
    }

    /// Sets the run's seed, so that a run the Host resumes derives the same
    /// nonce and the same `math.random` draws as the run it resumes.
    ///
    /// A Host passes back only the seed that `RunMeta` gave its recorder
    /// for that run.
    /// A seed the Host makes up may be guessable, and a guessable seed
    /// makes a guessable nonce.
    #[must_use]
    pub fn seed(mut self, seed: RunSeed) -> RunSetup {
        self.seed = Some(seed);
        self
    }

    /// Sets the stops of the run this one resumes. The loop passes each of
    /// these stops to `RunRecorder::record_stop` again where it acts on it,
    /// and a Host that resumes the run holds each answer recorded after a
    /// stop until the loop has noted that stop; a stop the Host raises
    /// before then is noted as one more stop, unless the loop sees it at
    /// the check of one of these stops, where the two are one stop.
    #[must_use]
    pub fn stops(mut self, stops: Vec<StopAt>) -> RunSetup {
        self.stops = stops;
        self
    }
}

impl fmt::Debug for RunSetup {
    /// Shows every field but the recorder, the broker, and the timer. The
    /// streaming callback shows as whether it is set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunSetup")
            .field("vfs", &self.vfs)
            .field("resources", &self.resources)
            .field("pack_wrapper", &self.pack_wrapper.is_some())
            .field("selected_model", &self.selected_model)
            .field("role_models", &self.role_models)
            .field("args", &self.args)
            .field("limits", &self.limits)
            .field("max_tool_calls_in_flight", &self.max_tool_calls_in_flight)
            .field("has_user", &self.has_user)
            .field("streaming", &self.streaming.is_some())
            .field("seed", &self.seed)
            .field("stops", &self.stops)
            .finish_non_exhaustive()
    }
}

/// Drives one run of a prompt for a Host.
///
/// It holds what the run needs: the Host it shares with every other run,
/// the parsed prompt it shares with every other run of that prompt, and
/// the run's own setup. [`Harness::run`] consumes it.
pub struct Harness {
    host: Arc<Host>,
    prompt: Arc<Prompt>,
    setup: RunSetup,
    control: RunControl,
    /// Ends the run's send queue when it drops: with the Harness, with the
    /// future `run` returns, polled or not, or as `run` returns, a refusal
    /// included.
    ended: EndOnDrop,
}

impl fmt::Debug for Harness {
    /// Shows the Host, the prompt's file, the setup, and the control.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("host", &self.host)
            .field("prompt", &self.prompt.file())
            .field("setup", &self.setup)
            .field("control", &self.control)
            .finish_non_exhaustive()
    }
}

/// How one run ended.
///
/// The recorder holds the same result under the same run id.
///
/// A run that failed is an `Err` in `result`, inside the `Ok` that
/// [`Harness::run`] returns. So the compiler warns about a report that
/// is dropped unread: `run().await?` alone reads the recorder's refusal
/// and nothing of how the run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "the report says how the run ended: a failed run is an `Err` in `result`"]
pub struct RunReport {
    /// The id the recorder issued for the run.
    pub run_id: RunId,
    /// How the run ended: its final text, which is the value the prompt
    /// returned, or the error that ended it. A cancel is the error whose
    /// code is `canceled`.
    pub result: Result<String, Error>,
    /// Messages sent to the main chain that the run
    /// never read, oldest first.
    pub unread: Vec<String>,
}

/// The failure that stops a run before `Harness::run` can record its
/// result: the recorder refused a write for run `run`, or refused to
/// begin it when `run` is `None`, or a resumed run's stops differ from
/// [`RunSetup::stops`].
///
/// It is `RecorderFailed`, with the refusal after `the run could not be
/// recorded: ` in its message, the refusal's facts, the refusal's prose
/// for [`DriveError::StopsDiffer`], and the run's `Run` fact when the
/// recorder issued one. Every other way a run ends is a recorded result
/// in a [`RunReport`].
fn unrecorded(run: Option<RunId>, refusal: &DriveError) -> Error {
    let code = ErrorCode::RecorderFailed;
    let (refusal, prose) = match refusal {
        DriveError::Recorder(refusal) => (refusal, code.prose()),
        DriveError::StopsDiffer(refusal) => (refusal, refusal.prose.as_str()),
    };
    let mut error = Error::new(code, "the run could not be recorded", prose).with_cause(refusal);
    error.facts.clone_from(&refusal.facts);
    match run {
        Some(run) => {
            error.facts.insert(ErrorFact::Run, run.get().into());
        }
        None => {
            error.facts.remove(&ErrorFact::Run);
        }
    }
    error
}

impl Harness {
    /// A Harness for one run of `prompt` on `host`, with `setup` as the
    /// run's own inputs.
    ///
    /// `prompt` is the handle `Host::parse` returned, or a clone of it:
    /// every run of one parsed prompt shares that prompt, so a Host that
    /// runs a prompt again clones the handle and parses nothing.
    ///
    /// The run is recorded through `setup.recorder`. It resolves its model
    /// and gets the model's replies through `setup.broker`, and it reads
    /// its start from `setup.timer` and sleeps through it. It runs under
    /// `setup.limits`. It makes its own instance of each Pack of
    /// `host` that the prompt picks, and its tool calls go to those
    /// instances, which drop when the run ends; when `setup.has_user` is
    /// false, it holds `runvil/user` unavailable instead of making it. A
    /// run has at most `setup.max_tool_calls_in_flight` tool calls in
    /// flight; the rest wait and start oldest first. All of this work
    /// happens in [`Harness::run`].
    #[must_use]
    pub fn new(host: Arc<Host>, prompt: Arc<Prompt>, setup: RunSetup) -> Harness {
        let control = RunControl::new(CancelHandle::new());
        Harness {
            host,
            prompt,
            setup,
            ended: EndOnDrop(Arc::clone(&control.sends)),
            control,
        }
    }

    /// Returns the control that steers this Harness's run from outside its
    /// future.
    ///
    /// Take it before calling [`Harness::run`], which consumes the Harness.
    #[must_use]
    pub fn control(&self) -> RunControl {
        self.control.clone()
    }

    /// Runs the prompt to its end and reports how it ended; the only error
    /// is `RecorderFailed`.
    ///
    /// # Errors
    /// Returns `RecorderFailed` when the recorder refuses a write, or, with
    /// the `Reason` fact `stops_differ`,
    /// when a resumed run's stops differ from [`RunSetup::stops`]; a run
    /// its Host canceled that ends with the `canceled` error is not refused
    /// for the notes it left. Either way the code is `RecorderFailed`, and
    /// the run is not recorded to its end. Its message holds the refusal
    /// after `the run could not be recorded: `, and its `Run` fact is the
    /// run the recorder issued, absent when the recorder refused to begin
    /// the run.
    pub async fn run(self) -> Result<RunReport, Error> {
        Box::pin(self.run_to_end()).await
    }

    async fn run_to_end(self) -> Result<RunReport, Error> {
        let Harness {
            host,
            prompt,
            setup,
            control,
            ended: _ended,
        } = self;

        let seed = setup
            .seed
            .unwrap_or_else(|| RunSeed::from_bytes(rand::random()));
        let started_at = setup.timer.now();
        let run_id = setup
            .recorder
            .begin_run(RunMeta { seed, started_at })
            .await
            .map_err(|refusal| unrecorded(None, &DriveError::Recorder(refusal)))?;
        let params = RunParams::new(seed, started_at);
        let recorded = |refusal: DriveError| unrecorded(Some(run_id), &refusal);

        let selected = setup.selected_model.as_ref();
        let resolving = pin!(resolve_run_models(
            selected,
            &setup.role_models,
            &*setup.broker
        ));
        let resolved_models = match select(control.cancel.canceled(), resolving).await {
            Either::Left(((), _)) => Err(Error::canceled()),
            Either::Right((resolved, _)) => resolved,
        };
        let (role_map, catalog) = match resolved_models {
            Ok(pair) => pair,
            Err(error) => {
                unreached(
                    setup.stops.first().copied(),
                    control.cancel.is_canceled() && error.is_canceled(),
                    Some(&error),
                )
                .map_err(recorded)?;
                return finish_run(&*setup.recorder, run_id, control.sends.end(), Err(error))
                    .await
                    .map_err(DriveError::Recorder)
                    .map_err(recorded);
            }
        };

        let Some((run, packs)) = prepare(
            &host,
            prompt,
            &setup,
            params,
            role_map,
            catalog,
            &control.cancel,
        )
        .await
        else {
            return finish_run(
                &*setup.recorder,
                run_id,
                control.sends.end(),
                Err(Error::canceled()),
            )
            .await
            .map_err(DriveError::Recorder)
            .map_err(recorded);
        };

        drive(run, &setup, packs, run_id, &control)
            .await
            .map_err(recorded)
    }
}

/// Ends a run's [`SendQueue`] when dropped, discarding what it still
/// holds.
struct EndOnDrop(Arc<SendQueue>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end();
    }
}

fn lookup_catalog_model(
    catalog: &ModelCatalog,
    id: &ModelId,
    role: Option<ModelRole>,
) -> Result<ModelInfo, Error> {
    catalog.get(id).cloned().ok_or_else(|| {
        let label = format!("{}/{}", id.server(), id.name());
        let code = ErrorCode::RequirementsUnmet;
        let msg = match role {
            Some(r) => format!(
                "the model `{label}` requested for role `{}` is absent from the fetched catalog",
                r.as_str()
            ),
            None => format!("the selected model `{label}` is absent from the fetched catalog"),
        };
        let mut error = Error::new(code, msg, code.prose());
        error.facts.insert(ErrorFact::Name, label.into());
        error.facts.insert(ErrorFact::Reason, "model_absent".into());
        error
    })
}

async fn resolve_run_models(
    selected: Option<&ModelId>,
    role_models: &BTreeMap<ModelRole, ModelId>,
    broker: &dyn InferenceBroker,
) -> Result<(BTreeMap<ModelRole, ModelInfo>, ModelCatalog), Error> {
    let listed = AssertUnwindSafe(async { broker.models().await })
        .catch_unwind()
        .await;
    let catalog = match listed {
        Ok(result) => result.map_err(|mut error| {
            error.message = format!("the model catalog could not be fetched: {}", error.message);
            error
        })?,
        Err(panic) => {
            tracing::error!(
                panic = panic_message(&*panic),
                "inference broker panicked while listing models"
            );
            return Err(Error::new(
                ErrorCode::Internal,
                "the model catalog could not be fetched: the inference broker panicked",
                ErrorCode::Internal.prose(),
            ));
        }
    };

    let mut resolved = BTreeMap::new();
    for (&role, id) in role_models {
        resolved.insert(role, lookup_catalog_model(&catalog, id, Some(role))?);
    }

    if let std::collections::btree_map::Entry::Vacant(slot) = resolved.entry(ModelRole::Default) {
        let default_info = match selected {
            Some(sel) => Some(lookup_catalog_model(&catalog, sel, None)?),
            None => catalog.models().first().cloned(),
        };
        if let Some(info) = default_info {
            slot.insert(info);
        }
    }

    Ok((resolved, catalog))
}

/// Makes the run's Packs from the Host's set and snapshots them once each
/// is ready, and builds the `Run` over `params` under `setup.limits`.
///
/// Returns `None` when `cancel` fires before or during the ready wait so
/// the Harness ends the run canceled before starting the Engine.
async fn prepare(
    host: &Host,
    prompt: Arc<Prompt>,
    setup: &RunSetup,
    params: RunParams,
    models: BTreeMap<ModelRole, ModelInfo>,
    catalog: ModelCatalog,
    cancel: &CancelHandle,
) -> Option<(Run, RunPacks)> {
    let mut packs = host
        .plugins
        .packs
        .snapshot(
            &prompt,
            setup.has_user,
            cancel,
            &host.attachments,
            setup.resources.as_ref().unwrap_or(&host.resources),
            setup.pack_wrapper.as_ref(),
        )
        .await?;
    let params = params
        .with_cancel(cancel.clone())
        .with_limits(setup.limits)
        .with_vfs(setup.vfs.clone())
        .with_tools(std::mem::take(&mut packs.catalog))
        .with_packs(std::mem::take(&mut packs.roster))
        .with_preludes(std::mem::take(&mut packs.preludes))
        .with_models(models)
        .with_catalog(catalog);

    let run = Run::new(prompt, &setup.args, params);
    Some((run, packs))
}

#[cfg(test)]
#[path = "harness-tests.rs"]
mod tests;
