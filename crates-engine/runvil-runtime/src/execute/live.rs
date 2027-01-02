//! Work prepared for a single live attempt, separate from the issued record.

use std::sync::Arc;
use std::time::Duration;

use runvil_context::InferenceRequest;
use runvil_engine_types::ids::Provenance;
use runvil_types::{
    InferenceRound, ModelBinding, ModelDescriptor, ToolCallOrigin, ToolDescriptor, ToolId,
};
use runvil_vfs::{Access, VfsOp};
use serde_json::Value;

use super::{EffectAnswer, EffectId, PackToolSets, VfsAsker};

/// A request prepared by [`Run::prepare_live`](super::Run::prepare_live).
/// Its id and provenance are those of the original request.
#[derive(Debug)]
#[must_use = "deliver one answer for the prepared effect"]
pub struct PreparedEffect {
    pub(super) id: EffectId,
    pub(super) provenance: Provenance,
    pub(super) work: LiveWork,
}

impl PreparedEffect {
    /// Separates the answer coordinates from the owned work to perform.
    #[must_use]
    pub fn into_parts(self) -> (EffectId, Provenance, LiveWork) {
        (self.id, self.provenance, self.work)
    }
}

/// Work to perform after replay and model checks. Use the supplied request
/// or answer, keeping the original issuance for recording.
#[derive(Debug)]
pub enum LiveWork {
    /// Send this request and answer with [`EffectAnswer::Chat`].
    Chat {
        /// Actual dispatch target for attribution and the answer descriptor.
        binding: ModelBinding,
        /// Validated conversation, advertised tools and effective options.
        request: InferenceRequest,
        /// Original round identity and origin for reporting and streaming.
        round: InferenceRound,
    },
    /// Prepare the offered Packs for the resolved model.
    Render {
        /// Section entry that requested the tools.
        entry: String,
        /// Active deployment checked against the offers.
        model: ModelDescriptor,
        /// Pack offers in the order required by [`EffectAnswer::Render`].
        offered: Vec<PackToolSets<ToolDescriptor>>,
    },
    /// Deliver this answer without performing outside work.
    Answer(EffectAnswer),
    /// Execute a tool call with its original context.
    ToolCall {
        /// Identity of the tool to invoke.
        tool: ToolId,
        /// Name the caller used.
        alias: String,
        /// Arguments supplied to the tool.
        args: Value,
        /// Section and source of the call.
        origin: ToolCallOrigin,
        /// Actual model that requested the tool, if a model made the call.
        model: Option<ModelDescriptor>,
        /// Whether a cooperative stop lets the tool finish.
        survives_stop: bool,
    },
    /// Perform a file operation using only its issued access view.
    Vfs {
        /// Determines whether the operation needs a full answer or a receipt.
        asker: VfsAsker,
        /// File access scoped to this operation.
        access: Arc<Access>,
        /// Operation to perform.
        op: VfsOp,
    },
    /// Wait for a timer and answer with [`EffectAnswer::Timer`].
    Timer {
        /// Length of the wait.
        duration: Duration,
    },
}
