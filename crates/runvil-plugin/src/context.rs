//! [`ToolContext`], what one tool call receives, [`ToolFiles`], through
//! which the call asks for file operations, and [`RenderContext`], what a
//! render learns about its section entry.

use std::fmt;

use runvil_types::{
    BoxFuture, Error, ErrorCode, ModelDescriptor, ToolCallOrigin, ToolCaller, ToolId,
};
use runvil_vfs::{VfsError, VfsOp, VfsOutcome};

/// The files of one tool call: the call asks for a file operation and
/// waits for its outcome.
///
/// The Harness reports each request to the run, which issues it as an
/// effect. The Harness performs the operation on the run's filesystem
/// with one blocking call, under the call's own identity and the run's
/// policy, records it, and resolves the request with the whole outcome.
/// So a run's record holds every operation a tool asks for here, in
/// order, and a later poll of the call receives the answer.
///
/// The operations are the ones [`VfsOp`] lists, with paths rooted at `/`
/// of the filesystem the Host gave the run. No path reaches a store.
pub trait ToolFiles: Send + Sync {
    /// Asks for `op` and resolves with its outcome.
    ///
    /// The request joins the call's queue when the returned future is
    /// first polled, and it goes out when the Harness takes it from the
    /// queue, which the Harness does only between two polls of the call.
    /// A future that is never polled, or that is dropped in the poll that
    /// first polled it, sends nothing. Dropping it later may be too late
    /// to take the request back: once it has gone out, the Harness
    /// performs the operation while the call is in flight and discards
    /// the outcome. A call that must know whether an operation happened
    /// awaits its outcome. A call may wait on several requests at once,
    /// and the Harness performs them one after another, in the order the
    /// call made them.
    ///
    /// The future resolves only while the Harness polls the call, so a
    /// call awaits it in its own future and never blocks on it.
    ///
    /// # Errors
    /// Resolves with the [`VfsError`] of an operation that failed: a path
    /// that is absent or refused, a policy that denies the operation, or
    /// a backend that fails.
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>>;
}

/// The Host's decision for one attempt. A lost or expired reply means `Deny`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    /// Try the described action once, subject to the configured access checks.
    AllowOnce,
    /// Stop before attempting the action.
    Deny,
}

/// One proposed action. Omit secrets. Only the action and effective target
/// identify the operation. Details are ordered display text. The complete
/// JSON encoding must fit in 256 KiB.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionRequest {
    /// An action identifier of 1 to 64 ASCII bytes from `[a-z0-9._-]`.
    pub action: String,
    /// The nonblank effective destination of this attempt.
    pub target: String,
    /// Nonblank labels and their values.
    pub details: Vec<(String, String)>,
}

impl PermissionRequest {
    /// Describe an action with no display details.
    #[must_use]
    pub fn new(action: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            target: target.into(),
            details: Vec::new(),
        }
    }

    /// Add a display label and its value.
    #[must_use]
    pub fn detail(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
        self.details.push((label.into(), value.into()));
        self
    }

    /// Whether this description fits the Plugin contract.
    #[must_use]
    pub fn valid(&self) -> bool {
        (1..=64).contains(&self.action.len())
            && self
                .action
                .bytes()
                .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
            && !self.target.trim().is_empty()
            && self
                .details
                .iter()
                .all(|(label, _)| !label.trim().is_empty())
            && serde_json::to_vec(self).is_ok_and(|json| json.len() <= 262_144)
    }
}

type Reviewer<'a> = dyn Fn(PermissionRequest) -> BoxFuture<'a, Approval> + Send + Sync + 'a;

/// What one tool call lends its Pack: facts about that call alone, the
/// called tool's id, the call's files, who made the call, and the model
/// of the round that asked for it.
///
/// The files are the call's one way to the run's filesystem. Every
/// operation the call asks for runs under one identity, the call's own,
/// which ends with the call, on paths rooted at `/`, and the run's record
/// holds each one. The filesystem checks no conflicts: an operation runs
/// whatever another call or task has read or written, and the later
/// write to a path is its content. A tool that edits a file as a read
/// and a later write can therefore lose a change that another task makes
/// between the two, where one [`VfsOp::StrReplace`] cannot. The context
/// borrows everything for the call alone, so a Pack cannot store the
/// files, move them into a spawned task or thread, or keep them past the
/// call.
///
/// The Harness reads resources at the start of each
/// live tool call and lends that snapshot to every step of the call.
pub struct ToolContext<'a> {
    tool: &'a ToolId,
    origin: &'a ToolCallOrigin,
    model: Option<&'a ModelDescriptor>,
    files: &'a dyn ToolFiles,
    output: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    approval: Option<&'a Reviewer<'a>>,
    resources: Option<&'a str>,
}

impl fmt::Debug for ToolContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("tool", &self.tool)
            .field("origin", &self.origin)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl<'a> ToolContext<'a> {
    /// Facts about one call: the tool id, its origin, and its files,
    /// with no model until [`with_model`](Self::with_model) names one.
    /// The Harness builds one per call.
    #[must_use]
    pub fn new(tool: &'a ToolId, origin: &'a ToolCallOrigin, files: &'a dyn ToolFiles) -> Self {
        Self {
            tool,
            origin,
            model: None,
            files,
            output: None,
            approval: None,
            resources: None,
        }
    }

    /// Receive untrusted progress text. Copy what you need and return promptly.
    #[must_use]
    pub fn with_output(mut self, sink: &'a (dyn Fn(&str) + Send + Sync)) -> Self {
        self.output = Some(sink);
        self
    }

    /// Enable review for this call. Give each question its own future.
    /// Return `Deny` on timeout or disconnection. Drop closes the question.
    #[must_use]
    pub fn with_approval(
        mut self,
        review: &'a (dyn Fn(PermissionRequest) -> BoxFuture<'a, Approval> + Send + Sync),
    ) -> Self {
        self.approval = Some(review);
        self
    }

    /// Whether the caller accepts progress.
    #[must_use]
    pub fn has_output(&self) -> bool {
        self.output.is_some()
    }

    /// Whether the caller requires review.
    #[must_use]
    pub fn has_approval(&self) -> bool {
        self.approval.is_some()
    }

    /// Offer a plain text update of at most 64 KiB, separate from the result.
    /// Empty or oversized updates are dropped. A sink panic stays inside `emit`.
    pub fn emit(&self, text: &str) {
        if let Some(output) = self.output
            && !text.is_empty()
            && text.len() <= 65_536
        {
            let _ignored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| output(text)));
        }
    }

    /// Disabled review skips `build` and returns success. A Plugin requiring
    /// positive approval must check [`Self::has_approval`] first and refuse
    /// when it is false. Approval permits one attempt, still subject to the
    /// filesystem policy and other access checks.
    ///
    /// # Errors
    /// Returns a tool error for an invalid question or a refusal.
    pub fn request_permission<'b>(
        &self,
        build: impl FnOnce() -> PermissionRequest + Send + 'b,
    ) -> BoxFuture<'b, Result<(), Error>>
    where
        'a: 'b,
    {
        let approval = self.approval;
        Box::pin(async move {
            let Some(review) = approval else {
                return Ok(());
            };
            let question = build();
            if !question.valid() {
                return Err(Error::from_text(
                    ErrorCode::ToolOther,
                    "invalid permission request",
                ));
            }
            match review(question).await {
                Approval::AllowOnce => Ok(()),
                Approval::Deny => Err(Error::from_text(ErrorCode::ToolOther, "permission denied")),
            }
        })
    }

    /// Overrides the run's `HostResources` with one pre-serialized JSON
    /// object for this call alone, without changing concurrent calls on
    /// the same run.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] without quoting `resources` when
    /// it is not a JSON object.
    pub fn with_resources(mut self, resources: &'a str) -> Result<Self, Error> {
        validate_resources_object(resources)?;
        self.resources = Some(resources);
        Ok(self)
    }

    /// Returns the explicit operation-local JSON object override, when set.
    #[must_use]
    pub fn resources(&self) -> Option<&'a str> {
        self.resources
    }

    /// Supplies the requesting round's model, even for an unnamed model origin.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] for a script call or if the
    /// origin names a different model.
    pub fn with_model(mut self, model: &'a ModelDescriptor) -> Result<Self, Error> {
        if self.origin.caller() != ToolCaller::Model {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                "a script tool call cannot have a requesting model",
            ));
        }
        if let Some(expected) = self.origin.model()
            && expected != model.id().name()
        {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                format!(
                    "tool call origin names model `{expected}`, got `{}`",
                    model.id().name()
                ),
            ));
        }
        self.model = Some(model);
        Ok(self)
    }

    /// The tool that was called. A Pack with several tools matches on
    /// its [`name`](ToolId::name) to pick one.
    #[must_use]
    pub fn tool(&self) -> &'a ToolId {
        self.tool
    }

    /// The call's files, through which it asks for each file operation
    /// as an effect the Harness performs and records.
    #[must_use]
    pub fn files(&self) -> &'a dyn ToolFiles {
        self.files
    }

    /// Who made the call and where.
    #[must_use]
    pub fn origin(&self) -> &'a ToolCallOrigin {
        self.origin
    }

    /// Returns the supplied model information. Script calls always return `None`.
    #[must_use]
    pub fn model(&self) -> Option<&'a ModelDescriptor> {
        self.model
    }
}

/// What a Pack learns about the section entry it renders for, in
/// [`Pack::render`](crate::Pack::render).
///
/// A section entry is one execution of a section: re-entering a section,
/// a fanout arm, a task, and a child started with `call` are each their
/// own entry. The Harness passes these facts as plain data to a C
/// Plugin through `RV_PACK_RENDER`.
#[non_exhaustive]
pub struct RenderContext<'a> {
    /// The section entry, the value Lua reads as `sys.id`.
    pub entry: &'a str,
    /// The model of the section's first round.
    pub model: &'a ModelDescriptor,
    resources: Option<&'a str>,
}

impl fmt::Debug for RenderContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderContext")
            .field("entry", &self.entry)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl<'a> RenderContext<'a> {
    /// A context naming the section entry `entry` and the model of its
    /// first round, `model`. The Harness builds one per render.
    #[must_use]
    pub fn new(entry: &'a str, model: &'a ModelDescriptor) -> Self {
        Self {
            entry,
            model,
            resources: None,
        }
    }

    /// Overrides the run's `HostResources` with one pre-serialized JSON
    /// object for this render alone, without changing concurrent calls on
    /// the same run.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] without quoting `resources` when
    /// it is not a JSON object.
    pub fn with_resources(mut self, resources: &'a str) -> Result<Self, Error> {
        validate_resources_object(resources)?;
        self.resources = Some(resources);
        Ok(self)
    }

    /// Returns the explicit operation-local JSON object override, when set.
    #[must_use]
    pub fn resources(&self) -> Option<&'a str> {
        self.resources
    }
}

fn validate_resources_object(resources: &str) -> Result<(), Error> {
    match serde_json::from_str::<serde_json::Value>(resources) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        _ => Err(Error::from_text(
            ErrorCode::InvalidValue,
            "operation resources must be a JSON object",
        )),
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the contexts a Pack receives: a tool call's getters and
    //! its `Debug` form, and the facts a render learns.

    use std::num::NonZeroU32;

    use runvil_types::{
        BoxFuture, ModelDescriptor, ModelId, ThinkingSupport, ToolCallOrigin, ToolCaller, ToolId,
    };
    use runvil_vfs::{VfsError, VfsOp, VfsOutcome};

    use super::{Approval, PermissionRequest, RenderContext, ToolContext, ToolFiles};

    #[test]
    fn permission_limits_apply_to_encoded_bytes_and_trimmed_labels() {
        for action in ["a", "a0._-", &"x".repeat(64)] {
            assert!(PermissionRequest::new(action, "x").valid());
        }
        for action in ["", "A", "é", "/", &"x".repeat(65)] {
            assert!(!PermissionRequest::new(action, "x").valid());
        }
        assert!(!PermissionRequest::new("a", " \t").valid());
        assert!(!PermissionRequest::new("a", "x").detail(" ", "v").valid());
        let mut q = PermissionRequest::new("a", "");
        q.target = "x".repeat(262_144 - serde_json::to_vec(&q).unwrap().len());
        assert!(q.valid());
        q.target.push('x');
        assert!(!q.valid());
    }

    #[test]
    fn progress_is_bounded_and_review_is_opt_in() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Waker};

        let calls = AtomicUsize::new(0);
        let sink = |text: &str| {
            calls.fetch_add(text.len(), Ordering::Relaxed);
            panic!("sink failed");
        };
        let (tool, origin) = (fetch(), model_origin());
        let cx = ToolContext::new(&tool, &origin, &NoFiles).with_output(&sink);
        cx.emit("");
        cx.emit(&"x".repeat(65_537));
        cx.emit(&"x".repeat(65_536));
        assert_eq!(calls.load(Ordering::Relaxed), 65_536);
        assert!(!cx.has_approval());
        let mut task = Context::from_waker(Waker::noop());
        let mut skipped = cx.request_permission(|| panic!("review disabled"));
        assert!(matches!(
            skipped.as_mut().poll(&mut task),
            Poll::Ready(Ok(()))
        ));
        let cx = cx.with_approval(&|_| Box::pin(async { Approval::Deny }));
        let mut denied = cx.request_permission(|| PermissionRequest::new("a", "x"));
        assert!(matches!(
            denied.as_mut().poll(&mut task),
            Poll::Ready(Err(_))
        ));
    }

    fn fetch() -> ToolId {
        ToolId::parse("web/fetch").expect("a two-segment tool id parses")
    }

    /// Files that answer every request with nothing, at once.
    struct NoFiles;

    impl ToolFiles for NoFiles {
        fn request(&self, _op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>> {
            Box::pin(std::future::ready(Ok(VfsOutcome::Unit)))
        }
    }

    fn model_origin() -> ToolCallOrigin {
        ToolCallOrigin::new("Fetch", ToolCaller::Model)
    }

    #[test]
    fn each_getter_returns_the_value_the_context_was_built_from() {
        let (tool, origin) = (fetch(), model_origin());
        let files = NoFiles;
        let cx = ToolContext::new(&tool, &origin, &files);
        assert!(std::ptr::eq(cx.tool(), &raw const tool));
        assert!(std::ptr::eq(cx.origin(), &raw const origin));
        assert!(std::ptr::addr_eq(cx.files(), &raw const files));
        assert_eq!(cx.tool().name(), "fetch");
        assert_eq!(cx.origin().caller(), ToolCaller::Model);
        assert_eq!(cx.model(), None);

        let model = ModelDescriptor::new(
            ModelId::new("test", "analyst").expect("a valid model id"),
            "A careful analysis model",
            NonZeroU32::new(8_192).expect("a non-zero context window"),
            ThinkingSupport::Switchable,
        );
        let cx = cx.with_model(&model).unwrap();
        assert_eq!(cx.model(), Some(&model));
        let script = ToolCallOrigin::new("Fetch", ToolCaller::Script);
        let other = model_origin().with_model("other").unwrap();
        for invalid in [&script, &other] {
            let error = ToolContext::new(&tool, invalid, &files)
                .with_model(&model)
                .unwrap_err();
            assert_eq!(error.code, runvil_types::ErrorCode::InvalidValue);
        }
    }

    #[test]
    fn a_tool_context_shows_its_tool_and_origin_in_debug_and_not_its_files() {
        let (tool, origin) = (fetch(), model_origin());
        let shown = format!("{:?}", ToolContext::new(&tool, &origin, &NoFiles));
        assert!(shown.starts_with("ToolContext { tool: "), "{shown}");
        assert!(
            shown.contains("\"fetch\"") && shown.contains("section: \"Fetch\""),
            "{shown}"
        );
        assert!(shown.ends_with(".. }"), "{shown}");
    }

    #[test]
    fn a_render_context_holds_the_entry_and_the_model_it_was_built_with() {
        let model = ModelDescriptor::new(
            ModelId::new("test", "analyst").expect("a valid model id"),
            "A careful analysis model",
            NonZeroU32::new(8_192).expect("a non-zero context window"),
            ThinkingSupport::Switchable,
        );
        let entry = String::from("chat-1");
        let cx = RenderContext::new(&entry, &model);
        assert_eq!(cx.entry, "chat-1");
        assert!(std::ptr::eq(cx.model, &raw const model));
        assert_eq!(cx.model.id().name(), "analyst");
    }
}
