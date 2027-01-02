//! The per-run Harness ([`Harness`], [`RunReport`]) and per-run setup
//! ([`RunSetup`], [`HostSink`]), plus model resolution
//! and Engine `Run` preparation.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use host_plugins::HostResources;
use runvil_context::InferenceBroker;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::EffectId;
use runvil_engine::vfs::VfsRef;
use runvil_engine::{Prompt, Run, RunLimits, RunParams, RunSeed};
use runvil_plugin::{Approval, PermissionRequest};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, InferenceRound, ModelBindingOptions, ModelCatalog,
    ModelId, ModelRole, ModelRoleMember, ModelSelection, RoleAssignment, StreamDelta,
    ToolCallOrigin, ToolId,
};
use serde_json::Value;

use crate::LiveServices;
use crate::effect_loop::{CommitLog, DriveError, RunControl, SendQueue, drive};
use crate::host::Host;
use crate::models::LiveRouting;
use crate::packs::RunPacks;
use crate::performers::Timer;
use crate::recorder::{Control, ControlPoint};
use crate::recorder::{RecordObserver, Recording, RunId, RunMeta, RunRecorder, StopCheck};

/// The tool calls a run has in flight at once unless its setup says
/// otherwise.
const DEFAULT_MAX_TOOL_CALLS_IN_FLIGHT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(9);

/// A plain text progress sink keyed by the live tool effect.
pub type ToolSink = Arc<dyn Fn(EffectId, &str) + Send + Sync>;

/// The Harness supplies the effect, tool and origin. The Pack describes the attempt.
pub type ToolReviewer = Arc<
    dyn Fn(EffectId, &ToolId, &ToolCallOrigin, PermissionRequest) -> BoxFuture<'static, Approval>
        + Send
        + Sync,
>;

/// A Host's callback for live `models.loop` previews. A `models.infer`
/// call returns only the finished reply.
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
/// the round with a fixed `Internal` error and logs the panic payload.
pub type HostSink = Arc<dyn Fn(InferenceRound, StreamDelta) + Send + Sync>;

/// Who manages the tool filesystem across replay and live execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileSource {
    /// The Harness creates an isolated volume; history can restore its contents.
    PrivateMemory,
    /// The caller supplies the volume. Replay must leave it untouched.
    CallerManaged,
}

/// Everything one run gets on top of its Host. The launcher builds one
/// per run, and the Harness reads each field once and keeps it for the
/// run.
pub struct RunSetup {
    pub(crate) observer: Option<Arc<dyn RecordObserver>>,
    pub(crate) recorder: Arc<dyn RunRecorder>,
    /// Optional startup and effect history paired with this run's recorder.
    pub(crate) history: Option<Arc<dyn crate::RunHistory>>,
    /// Optional hooks for live tools and renders.
    pub live_services: Option<Arc<dyn LiveServices>>,
    /// Supplies the broker for live model rounds.
    pub(crate) broker: Result<Arc<dyn InferenceBroker>, Error>,
    /// Stamps the run's start and performs the run's `Timer` effects.
    pub timer: Arc<dyn Timer>,
    vfs: VfsRef,
    file_source: FileSource,
    /// Per-execution replacement for the Host's resource defaults.
    pub resources: Option<HostResources>,
    /// The default when [`Self::role_models`] omits [`ModelRole::DEFAULT`].
    /// When both are unset, `default` stays unbound.
    pub selected_model: Option<ModelId>,
    roles: BTreeMap<ModelRole, RoleAssignment<ModelRoleMember>>,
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
    /// Live progress only. See [`Self::tool_output`].
    pub tool_output: Option<ToolSink>,
    /// Optional interactive review. See [`Self::tool_approval`].
    pub tool_approval: Option<ToolReviewer>,
    /// The seed of the run this one resumes, as `RunMeta` gave it to the
    /// recorder.
    /// `None` draws a new seed from the OS random source.
    pub seed: Option<RunSeed>,
    /// Recorded actions in acceptance order.
    pub controls: Vec<(ControlPoint, Control)>,
}

impl RunSetup {
    /// A setup over `recorder`, `broker`, and `timer`. Takes `selected_model`
    /// and `roles` once from [`InferenceBroker::model_selection`],
    /// without listing models. The Host can replace either field for this
    /// run. The default role takes precedence over the selected model; when
    /// both are unset, `default` stays unbound.
    ///
    /// The remaining fields start at their defaults: an empty memory
    /// filesystem, `{}` as the arguments, `RunLimits::default()`, at most
    /// 10 tool calls in flight, no user, no streaming, a fresh seed drawn
    /// at startup and no stops.
    ///
    /// The setup stores each `Arc` as supplied. Pass `Arc::new(service)`
    /// for a new service or `recorder.clone()` to keep a handle to the
    /// same recorder after the run.
    #[must_use]
    pub fn new(
        recorder: Arc<dyn RunRecorder>,
        broker: Arc<dyn InferenceBroker>,
        timer: Arc<dyn Timer>,
    ) -> RunSetup {
        Self::build(recorder, None, Ok(broker), timer)
    }
    /// Run local work and refuse inference with the supplied error.
    #[must_use]
    pub fn offline(recorder: Arc<dyn RunRecorder>, reason: Error, timer: Arc<dyn Timer>) -> Self {
        Self::build(recorder, None, Err(reason), timer)
    }

    /// Restore archived inputs, then use this broker or refusal for live inference.
    #[must_use]
    pub fn restored(
        recording: Recording,
        broker: Result<Arc<dyn InferenceBroker>, Error>,
        timer: Arc<dyn Timer>,
    ) -> Self {
        Self::build(recording.recorder, Some(recording.history), broker, timer)
    }

    fn build(
        recorder: Arc<dyn RunRecorder>,
        history: Option<Arc<dyn crate::RunHistory>>,
        broker: Result<Arc<dyn InferenceBroker>, Error>,
        timer: Arc<dyn Timer>,
    ) -> RunSetup {
        let selection = broker
            .as_ref()
            .map(|b| b.model_selection())
            .unwrap_or_default();
        RunSetup {
            recorder,
            history,
            observer: None,
            live_services: None,
            broker,
            timer,
            vfs: VfsRef::default(),
            file_source: FileSource::PrivateMemory,
            resources: None,
            selected_model: selection.selected_model,
            roles: selection.roles,
            args: "{}".to_owned(),
            limits: RunLimits::default(),
            max_tool_calls_in_flight: DEFAULT_MAX_TOOL_CALLS_IN_FLIGHT,
            has_user: false,
            streaming: None,
            tool_output: None,
            tool_approval: None,
            seed: None,
            controls: Vec::new(),
        }
    }

    /// Receive best-effort notifications after successful recording or comparison.
    #[must_use]
    pub fn observe(mut self, observer: Arc<dyn RecordObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub(crate) fn notify(&self, callback: impl FnOnce(&dyn RecordObserver)) {
        if let Some(observer) = &self.observer {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| callback(observer.as_ref())));
        }
    }

    /// The configured broker source, independent of tool and render overrides.
    ///
    /// # Errors
    /// Returns the original setup refusal when inference is unavailable.
    pub fn broker(&self) -> Result<&Arc<dyn InferenceBroker>, &Error> {
        self.broker.as_ref()
    }

    /// Sets live tool and render hooks independently of broker resolution.
    /// Resource readers can share the initialized values with these services.
    #[must_use]
    pub fn live_services(mut self, services: Arc<dyn LiveServices>) -> Self {
        self.live_services = Some(services);
        self
    }

    pub(crate) fn tool_services(&self) -> Option<&Arc<dyn LiveServices>> {
        self.live_services.as_ref()
    }

    fn take_selection(&mut self) -> ModelSelection {
        ModelSelection {
            selected_model: self.selected_model.take(),
            roles: std::mem::take(&mut self.roles),
        }
    }

    /// Replaces the Host's resources for this execution, even when empty.
    /// Preparation shares the readers; a live tool call reads their values.
    #[must_use]
    pub fn resources(mut self, resources: HostResources) -> Self {
        self.resources = Some(resources);
        self
    }

    /// The ownership choice is independent of previous access and handle count.
    #[must_use]
    pub fn file_source(&self) -> FileSource {
        self.file_source
    }

    /// History can reconstruct tool mutations here before startup. Caller-managed
    /// files and the Engine's separate prompt stores are never exposed here.
    #[must_use]
    pub fn private_memory(&self) -> Option<&VfsRef> {
        (self.file_source == FileSource::PrivateMemory).then_some(&self.vfs)
    }

    /// Supply caller-managed tool files, even for a default memory volume.
    #[must_use]
    pub fn vfs(mut self, vfs: VfsRef) -> RunSetup {
        self.vfs = vfs;
        self.file_source = FileSource::CallerManaged;
        self
    }

    /// Replaces the selected model, keeping all role bindings.
    #[must_use]
    pub fn selected_model(mut self, model: ModelId) -> RunSetup {
        self.selected_model = Some(model);
        self
    }

    /// Change one role, preserving sibling bindings from the broker or replacement.
    #[must_use]
    pub fn role_model(self, role: ModelRole, id: ModelId) -> Self {
        self.role_model_with_options(role, id, ModelBindingOptions::new())
    }

    /// Change one role together with caller-supplied [`ModelBindingOptions`]
    /// defaults, preserving sibling bindings from the broker or replacement.
    #[must_use]
    pub fn role_model_with_options(
        mut self,
        role: ModelRole,
        id: ModelId,
        options: ModelBindingOptions,
    ) -> Self {
        self.roles.insert(
            role,
            RoleAssignment::Scalar(ModelRoleMember { id, options }),
        );
        self
    }

    /// Replaces one role with an ordered list, preserving duplicates and explicit empties.
    /// List execution is rejected at setup until the Engine supports it.
    #[must_use]
    pub fn role_list(mut self, role: ModelRole, members: Vec<ModelRoleMember>) -> Self {
        self.roles.insert(role, RoleAssignment::List(members));
        self
    }

    /// Replace every role, discarding earlier edits. An empty map clears all
    /// roles. Omit this call to inherit the broker's roles.
    #[must_use]
    pub fn role_models(mut self, role_models: BTreeMap<ModelRole, ModelId>) -> RunSetup {
        self.roles = role_models
            .into_iter()
            .map(|(role, id)| {
                (
                    role,
                    RoleAssignment::Scalar(ModelRoleMember {
                        id,
                        options: ModelBindingOptions::new(),
                    }),
                )
            })
            .collect();
        self
    }

    /// Replaces defaults across bound scalar roles, leaving lists intact.
    #[must_use]
    pub fn role_options(
        mut self,
        mut role_options: BTreeMap<ModelRole, ModelBindingOptions>,
    ) -> RunSetup {
        for (role, value) in &mut self.roles {
            if let RoleAssignment::Scalar(member) = value {
                member.options = role_options.remove(role).unwrap_or_default();
            }
        }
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

    /// Sends `sink` the round and each live text or reasoning preview from
    /// a section's `models.loop`. A `models.infer` call returns only the
    /// finished reply. See [`HostSink`] for the callback rules.
    #[must_use]
    pub fn streaming(
        mut self,
        sink: impl Fn(InferenceRound, StreamDelta) + Send + Sync + 'static,
    ) -> RunSetup {
        self.streaming = Some(Arc::new(sink));
        self
    }

    /// Display untrusted progress beside a live tool call. Copy or discard it
    /// promptly without reentering the Harness. Replay skips this callback.
    #[must_use]
    pub fn tool_output(mut self, sink: impl Fn(EffectId, &str) + Send + Sync + 'static) -> Self {
        self.tool_output = Some(Arc::new(sink));
        self
    }

    /// Enable review of live attempts. Check the action and target against
    /// the supplied tool and origin. Give each request its own reply channel.
    /// Return `Deny` on timeout or reviewer loss. Cancellation drops the future.
    #[must_use]
    pub fn tool_approval<F: Future<Output = Approval> + Send + 'static>(
        mut self,
        review: impl Fn(EffectId, &ToolId, &ToolCallOrigin, PermissionRequest) -> F
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.tool_approval = Some(Arc::new(move |id, tool, origin, question| {
            Box::pin(review(id, tool, origin, question))
        }));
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
    /// Replay controls in their recorded order.
    ///
    /// Without a history, controls constrain live work. If only a tool's
    /// file request can reach the next cancellation, the Harness polls
    /// only tools. A tool waiting on a held model round can wait until
    /// the Host cancels the run through [`RunControl::cancel`].
    #[must_use]
    pub fn controls(mut self, controls: Vec<(ControlPoint, Control)>) -> Self {
        self.controls = controls;
        self
    }
}

impl fmt::Debug for RunSetup {
    /// Shows the broker source and whether the optional hooks are set.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunSetup")
            .field("history", &self.history.is_some())
            .field("broker", &self.broker.is_ok())
            .field("tool_render_override", &self.live_services.is_some())
            .field("file_source", &self.file_source)
            .field("vfs", &self.vfs)
            .field("resources", &self.resources)
            .field("selected_model", &self.selected_model)
            .field("roles", &self.roles)
            .field("args", &self.args)
            .field("limits", &self.limits)
            .field("max_tool_calls_in_flight", &self.max_tool_calls_in_flight)
            .field("has_user", &self.has_user)
            .field("tool_output", &self.tool_output.is_some())
            .field("tool_approval", &self.tool_approval.is_some())
            .field("streaming", &self.streaming.is_some())
            .field("seed", &self.seed)
            .field("controls", &self.controls)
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
    /// Messages sent to the main chain that the run never read, oldest
    /// first. When the loop stalls and ends the run with an internal error,
    /// it reports only messages the loop had not yet delivered to the run.
    pub unread: Vec<String>,
}

/// The failure that stops a run before `Harness::run` can record its
/// result: the recorder or history refused the run, or a resumed run's
/// stops differ from [`RunSetup::controls`].
///
/// It is `RecorderFailed`, with the refusal after `the run could not be
/// recorded: ` in its message, the refusal's facts, the refusal's prose
/// for [`DriveError::StopsDiffer`], and the run's `Run` fact when the
/// recorder issued one. Every other way a run ends is a recorded result
/// in a [`RunReport`].
fn unrecorded(run: Option<RunId>, refusal: &DriveError) -> Error {
    let code = ErrorCode::RecorderFailed;
    let (refusal, prose) = match refusal {
        DriveError::Recorder(refusal) | DriveError::Diverged(refusal) => (refusal, code.prose()),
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
    /// The configured recorder accepts each record. A history can restore
    /// its start, decisions and answers. Live rounds obtain their broker
    /// from the configured broker source. The run uses `setup.timer` for time and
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

    /// Runs the prompt to its end and reports how it ended.
    /// A broker or catalog setup failure ends the run as an error in
    /// [`RunReport::result`], before a provider attempt. A replay or
    /// continuation without live model work skips that preparation.
    ///
    /// # Errors
    /// A raw prompt bypassing [`Host::parse`] can fail [`Prompt::check_version`]
    /// directly, before history, recording, catalog capture or Pack preparation.
    /// Returns `RecorderFailed` when the recorder or history refuses the run, or, with
    /// the `Reason` fact `stops_differ`,
    /// when a resumed run's stops differ from [`RunSetup::controls`]; a run
    /// its Host canceled that ends with the `canceled` error is not refused
    /// for the notes it left. Either way the code is `RecorderFailed`, and
    /// a stop mismatch is recorded as a failure. The message holds the refusal
    /// after `the run could not be recorded: `. The `Run` fact appears
    /// only after the recorder issues an id. History can refuse startup
    /// before the Harness even asks the recorder to begin.
    pub async fn run(self) -> Result<RunReport, Error> {
        Box::pin(self.run_to_end()).await
    }

    async fn run_to_end(self) -> Result<RunReport, Error> {
        self.prompt.check_version().inspect_err(|_| {
            if let Some(history) = &self.setup.history {
                history.refused_before_start();
            }
        })?;
        let Harness {
            host,
            prompt,
            mut setup,
            control,
            ended: _ended,
        } = self;

        let before_start = |error| unrecorded(None, &DriveError::Recorder(error));
        let restored_start = match setup.history.clone() {
            Some(history) => history
                .start(control.clone(), &prompt, &mut setup)
                .map_err(before_start)?,
            None => None,
        };
        let saved = setup
            .history
            .as_ref()
            .map(|history| history.recorded_inputs())
            .transpose()
            .map_err(before_start)?
            .flatten();
        if saved.is_none()
            && setup
                .history
                .as_ref()
                .is_some_and(|h| h.replayed_prefix_len() > 0)
        {
            return Err(before_start(crate::recorder::make_recorder_error(
                "replay requires archived inputs",
            )));
        }
        let seed = setup
            .seed
            .unwrap_or_else(|| RunSeed::from_bytes(rand::random()));
        let started_at = restored_start.unwrap_or_else(|| setup.timer.now());
        let choices = setup.take_selection();
        let mut log =
            CommitLog::begin(&setup, &RunMeta { seed, started_at }).map_err(before_start)?;
        let run_id = log.run_id;
        let params = RunParams::new(seed, started_at);
        let recorded = |refusal: DriveError| unrecorded(Some(run_id), &refusal);
        let refused = |error| recorded(DriveError::Recorder(error));
        let initial = log.point(StopCheck::BeforeStep);
        if log.take_cancel(initial) {
            control.cancel();
        }
        let mut finish = |error: Error| {
            let canceled = control.cancel.is_canceled() && error.is_canceled();
            log.unreached(canceled, Some(&error))
                .map_err(|e| recorded(log.close_mismatch(e, control.sends.end())))?;
            if canceled {
                log.record_cancel(initial, None).map_err(recorded)?;
            }
            log.finish(control.sends.end(), Err(error))
                .map_err(recorded)
        };

        if control.cancel.is_canceled() {
            return finish(Error::canceled());
        }
        let Ok(live) =
            std::panic::catch_unwind(AssertUnwindSafe(|| LiveRouting::new(&setup, choices)))
        else {
            return finish(Error::from_text(
                ErrorCode::Internal,
                "the inference broker panicked while providing its catalog",
            ));
        };
        let offline;
        let (saved, catalog, selection, active_refusal) =
            if let Some((packs, ref catalog, ref selection)) = saved {
                let refusal = setup
                    .history
                    .as_ref()
                    .map(|history| history.recorded_refusal())
                    .transpose()
                    .map_err(refused)?
                    .flatten();
                (Some(packs), catalog, selection, refusal)
            } else {
                let (catalog, selection) = match &live {
                    LiveRouting::Ready {
                        catalog, selection, ..
                    } => {
                        if let Err(error) = prompt
                            .model_requirements()
                            .check_selection(catalog, selection)
                        {
                            return finish(error);
                        }
                        (catalog, selection)
                    }
                    LiveRouting::Unavailable(_) => {
                        offline = (ModelCatalog::empty(), ModelSelection::default());
                        (&offline.0, &offline.1)
                    }
                };
                (None, catalog, selection, live.refusal().cloned())
            };
        let params = params.with_models(catalog.clone(), selection.clone());
        let Some((mut run, packs)) = prepare(
            &host,
            prompt,
            &setup,
            params,
            catalog,
            selection,
            run_id,
            saved,
            &control.cancel,
        )
        .await
        .map_err(refused)?
        else {
            return finish(Error::canceled());
        };
        if let Some(reason) = active_refusal.clone() {
            run.set_inference_refusal(Some(reason));
        }
        drive(
            run,
            log,
            packs,
            &live,
            (catalog, selection),
            active_refusal,
            &control,
        )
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

/// Makes the run's Packs from the Host's set and snapshots them once each
/// is ready, and builds the `Run` over `params` under `setup.limits`.
///
/// Cancellation during preparation ends the run before starting the Engine.
/// A history refusal stops recording before the first step.
async fn prepare(
    host: &Host,
    prompt: Arc<Prompt>,
    setup: &RunSetup,
    params: RunParams,
    catalog: &ModelCatalog,
    selection: &ModelSelection,
    run_id: RunId,
    saved: Option<Value>,
    cancel: &CancelHandle,
) -> Result<Option<(Run, RunPacks)>, Error> {
    let Some(mut packs) = host
        .packs
        .snapshot(
            &prompt,
            setup.has_user,
            cancel,
            &host.attached,
            setup.resources.as_ref().unwrap_or(&host.resources),
            saved.as_ref(),
        )
        .await
    else {
        return Ok(None);
    };
    if let Some(history) = &setup.history {
        let manifest = packs.manifest(host.attached.plugin_set())?;
        history.prepared(run_id, manifest, catalog, selection)?;
        if cancel.is_canceled() {
            return Ok(None);
        }
    }
    let params = params
        .with_cancel(cancel.clone())
        .with_limits(setup.limits)
        .with_vfs(setup.vfs.clone())
        // Share the immutable catalog with the driver for replay subscriptions.
        .with_tools(packs.catalog.clone())
        .with_packs(std::mem::take(&mut packs.roster))
        .with_preludes(std::mem::take(&mut packs.preludes));

    let run = Run::new(prompt, &setup.args, params);
    Ok(Some((run, packs)))
}

#[cfg(test)]
#[path = "harness-tests.rs"]
mod tests;

#[cfg(test)]
mod startup_tests {
    use std::sync::OnceLock;
    use std::time::Duration;

    use runvil_engine::ids::Provenance;
    use runvil_engine::vfs::VfsOp;
    use runvil_types::{BoxFuture, Timestamp};
    use serde_json::Value;

    use super::*;
    use crate::recorder::MemoryRecorder;
    use crate::{FindTextPrompt, Replay, RunHistory};

    struct NoClock;

    impl Timer for NoClock {
        fn now(&self) -> Timestamp {
            unreachable!("the history supplies the logical start")
        }

        fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
            unreachable!()
        }
    }

    #[derive(Clone, Copy)]
    enum RefuseAt {
        Start,
        Prepared,
    }

    struct Startup {
        recorder: Arc<MemoryRecorder>,
        prepared: OnceLock<Value>,
        reject: Option<RefuseAt>,
    }

    const SEED: RunSeed = RunSeed::from_bytes([23; 32]);

    impl RunHistory for Startup {
        fn start(
            &self,
            _: RunControl,
            prompt: &Prompt,
            setup: &mut RunSetup,
        ) -> Result<Option<Timestamp>, Error> {
            assert_eq!(prompt.file(), "demo");
            assert!(self.recorder.meta(RunId::from_raw(1)).is_none());
            if matches!(self.reject, Some(RefuseAt::Start)) {
                return Err(Error::from_text(ErrorCode::RecorderFailed, "start refused"));
            }
            setup.seed = Some(SEED);
            setup.has_user = true;
            Ok(Some(Timestamp::UNIX_EPOCH))
        }

        fn recorded_inputs(&self) -> Result<Option<(Value, ModelCatalog, ModelSelection)>, Error> {
            Ok(Some((
                serde_json::json!({}),
                ModelCatalog::empty(),
                ModelSelection::default(),
            )))
        }

        fn prepared(
            &self,
            run: RunId,
            packs: Value,
            _: &ModelCatalog,
            _: &ModelSelection,
        ) -> Result<(), Error> {
            let meta = self.recorder.meta(run).unwrap();
            assert_eq!(meta.seed, SEED);
            assert_eq!(meta.started_at, Timestamp::UNIX_EPOCH);
            assert!(self.recorder.records(run).is_empty());
            self.prepared.set(packs).unwrap();
            if matches!(self.reject, Some(RefuseAt::Prepared)) {
                return Err(Error::from_text(ErrorCode::RecorderFailed, "Pack mismatch"));
            }
            Ok(())
        }

        fn replay(&self, _: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error> {
            unreachable!()
        }

        fn unread(&self, _: &[String]) {}
    }

    #[tokio::test]
    async fn history_restores_before_begin_and_checks_prepared_packs_before_stepping() {
        let source = "---\nname: demo\ndescription: d\nrunvil: 0\nuses: [user]\n---\n\n\
                      ## Only\n\n```lua\nreturn 'done'\n```\n";
        let host = Host::builder(FindTextPrompt::new("demo", source)).build();
        let prompt = host.parse("demo").unwrap();
        for reject in [None, Some(RefuseAt::Start), Some(RefuseAt::Prepared)] {
            let startup = Arc::new(Startup {
                recorder: Arc::new(MemoryRecorder::new()),
                prepared: OnceLock::new(),
                reject,
            });
            let setup = RunSetup::restored(
                crate::recorder::Recording::paired(startup.recorder.clone(), startup.clone()),
                Err(Error::unavailable()),
                Arc::new(NoClock),
            );
            let setup = setup.selected_model(ModelId::new("unavailable", "model").unwrap());
            let result = Harness::new(host.clone(), prompt.clone(), setup)
                .run()
                .await;
            if matches!(reject, Some(RefuseAt::Start)) {
                let error = result.unwrap_err();
                assert_eq!(error.code, ErrorCode::RecorderFailed);
                assert!(!error.facts.contains_key(&ErrorFact::Run));
                assert!(startup.recorder.meta(RunId::from_raw(1)).is_none());
                assert!(startup.prepared.get().is_none());
                continue;
            }
            let manifest = startup.prepared.get().unwrap();
            assert!(
                manifest["roster"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|pack| pack["id"] == "user" && pack["available"] == true)
            );
            if reject.is_some() {
                let error = result.unwrap_err();
                assert_eq!(error.code, ErrorCode::RecorderFailed);
                assert_eq!(error.facts[&ErrorFact::Run], 1);
                assert!(startup.recorder.records(RunId::from_raw(1)).is_empty());
                assert!(startup.recorder.result(RunId::from_raw(1)).is_none());
            } else {
                assert_eq!(result.unwrap().result.unwrap(), "done");
            }
        }
    }
}
