//! Work prepared for a single live attempt, separate from the issued record.

use std::time::Duration;

use runvil_context::InferenceRequest;
use runvil_engine_types::ids::Provenance;
use runvil_types::{InferenceRound, ModelBinding, ModelDescriptor, ToolDescriptor};

use super::{EffectAnswer, EffectId, PackToolSets, ToolCallRequest, VfsRequest};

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
    ToolCall(ToolCallRequest),
    /// Perform a file operation using only its issued access view.
    Vfs(VfsRequest),
    /// Wait for a timer and answer with [`EffectAnswer::Timer`].
    Timer {
        /// Length of the wait.
        duration: Duration,
    },
}
