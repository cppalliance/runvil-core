//! [`TestCall`]: lends a [`ToolContext`] to a Plugin crate's own tests.

use runvil_engine_types::future::BoxFuture;
use runvil_engine_types::models::ModelInfo;
use runvil_engine_types::tools::{ToolCallOrigin, ToolCaller, ToolId};
use runvil_vfs::{Access, Origin, VfsError, VfsOp, VfsOutcome, VfsRef};

use crate::{ToolContext, ToolFiles};

/// One tool call a test makes directly, without a Harness.
///
/// It owns everything a [`ToolContext`] borrows: the called tool's id, a
/// fresh in-memory filesystem of its own, an origin naming the
/// section `Test` and a caller that is the script unless
/// [`with_caller`](TestCall::with_caller) names another, and the model
/// [`with_model`](TestCall::with_model) sets. The context's
/// files reach that one filesystem, and a request through them is
/// answered at once: its future performs the operation at its first poll
/// and is ready then. So a test
/// seeds a file with a write through the files before the call, and
/// reads what the call left with a read through them after it. A test
/// calls the Pack's factory for the instance it calls.
#[derive(Debug)]
pub struct TestCall {
    tool: ToolId,
    files: AnsweredAtOnce,
    origin: ToolCallOrigin,
    model: Option<ModelInfo>,
}

/// The files of a [`TestCall`]: each request is performed at the first
/// poll of its future, on the call's own in-memory filesystem. A request
/// that is never polled is never performed, as under the Harness.
#[derive(Debug)]
struct AnsweredAtOnce(Access);

impl ToolFiles for AnsweredAtOnce {
    fn request(&self, op: VfsOp) -> BoxFuture<'_, Result<VfsOutcome, VfsError>> {
        Box::pin(async move { self.0.perform(&op) })
    }
}

impl TestCall {
    /// A call of `tool` from the script of the section `Test`, over a
    /// fresh in-memory filesystem.
    ///
    /// # Panics
    /// Panics when the fresh in-memory filesystem refuses the access,
    /// which its backend never does.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "a test fixture; the in-memory backend accepts every acquire"
    )]
    pub fn new(tool: ToolId) -> TestCall {
        let access = VfsRef::default()
            .acquire(Origin::new("plugin test"))
            .expect("a fresh memory filesystem acquires");
        let origin = ToolCallOrigin::new("Test", ToolCaller::Script);
        TestCall {
            tool,
            files: AnsweredAtOnce(access),
            origin,
            model: None,
        }
    }

    /// Switching to a script clears the model. Selecting the current
    /// caller again preserves its attribution.
    #[must_use]
    pub fn with_caller(mut self, caller: ToolCaller) -> TestCall {
        if self.origin.caller() != caller {
            self.origin = ToolCallOrigin::new("Test", caller);
            self.model = None;
        }
        self
    }

    /// Returns the call with `model` as the round's model, and its
    /// origin naming `model`'s name under [`ToolCaller::Model`].
    ///
    /// # Panics
    /// Panics if a model origin rejects the model's own name.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "the fixture creates a model origin here"
    )]
    pub fn with_model(mut self, model: ModelInfo) -> TestCall {
        self.origin = ToolCallOrigin::new("Test", ToolCaller::Model)
            .with_model(model.id().name())
            .expect("a model origin accepts a model name");
        self.model = Some(model);
        self
    }

    /// Lends the context to one call.
    ///
    /// # Panics
    /// Panics if the fixture's model disagrees with its origin. The
    /// builders update both together.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "the fixture sets the origin and model together"
    )]
    pub fn context(&self) -> ToolContext<'_> {
        let cx = ToolContext::new(&self.tool, &self.origin, &self.files);
        match &self.model {
            Some(model) => cx.with_model(model).expect("the origin names this model"),
            None => cx,
        }
    }
}
