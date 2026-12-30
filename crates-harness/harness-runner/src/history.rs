//! Optional per-execution history. The driver retains control of dispatch,
//! ordering and cancellation. A history supplies inputs, never performers.

use std::sync::Arc;

use runvil_context::InferenceBroker;
use runvil_engine::Prompt;
use runvil_engine::effect::{EffectAnswer, EffectId};
use runvil_engine::ids::Provenance;
use runvil_engine::vfs::VfsOp;
use runvil_types::{
    BoxFuture, Error, InferenceRoundId, ModelBinding, ModelCatalog, ModelSelection, PackId,
    Timestamp, ToolId,
};
use serde_json::Value;

use crate::recorder::{CancelAt, RunId};
use crate::{RunControl, RunSetup};

/// The next action for an effect, identified before performer dispatch.
#[derive(Debug)]
pub enum Replay {
    /// Run the performer only after the recorded prefix and stops settle.
    Live,
    /// Deliver the stored answer at its original record position.
    Recorded {
        /// Zero-based position of the answer in the history.
        at: usize,
        /// Complete result, including failures and dropped effects.
        answer: EffectAnswer,
    },
    /// Keep the effect outstanding until its recorded stop.
    Stopped,
}

/// Unresolved model choices and a possibly partial local catalog in provider order.
pub type RunModels = (ModelSelection, ModelCatalog);

/// Supplies local model information for replay and prepares live services
/// when the driver needs a model or tool.
pub trait LiveServices: Send + Sync {
    /// Return current model choices for Lua from memory alone. Leave the
    /// result empty when unavailable. Keep discovery and credentials in
    /// [`Self::resolve_broker`].
    fn local_models(&self) -> RunModels {
        RunModels::default()
    }

    /// Prepare the current broker once after the prefix is verified and
    /// before the first live model batch starts. Rounds and renders share
    /// its selection and catalog for this run. A setup error ends the run
    /// before inference. Ready brokers and tool-only runs skip this hook.
    fn resolve_broker(&self) -> BoxFuture<'_, Result<Arc<dyn InferenceBroker>, Error>> {
        Box::pin(async { Err(Error::unavailable()) })
    }

    /// Check each live render before dispatch. `packs` lists only the
    /// Packs with a nonempty Static Set or Dynamic Set in that render.
    /// This check must be synchronous and free of external effects.
    ///
    /// # Errors
    /// Refuse continuation if a Pack needs private state that replay skipped.
    fn prepare_render(&self, _packs: &[PackId]) -> Result<(), Error> {
        Ok(())
    }

    /// Prepare the tool after the recorded prefix and its stops have settled.
    /// An error answers the effect before invoking the tool.
    fn prepare_tool<'a>(&'a self, _tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
}

/// A history paired with the run's recorder. Record callbacks are serialized
/// by the driver. The driver consumes the selected prefix synchronously
/// before submitting outstanding requests for live work.
/// Startup and deferred readiness precede opening the recorder. Pack preparation
/// precedes requests. Each accepted request precedes replay selection, each
/// accepted answer precedes Pack observation and Engine resume, and unread
/// messages precede terminal commit. Refusal interrupts recording. Dropping
/// the run future can leave an open recording.
pub trait RunHistory: Send + Sync {
    /// The Harness rejected the prompt before calling [`Self::start`].
    /// Release unused startup state without disturbing an active run.
    fn refused_before_start(&self) {}

    /// Capture the program and bind its control before the recorder begins.
    /// Return the original logical start for a replay.
    ///
    /// # Errors
    /// Rejects incompatible or reused sessions.
    fn start(
        &self,
        control: RunControl,
        prompt: &Prompt,
        setup: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error>;

    /// Return the prepared Pack manifest when startup is ready for replay.
    /// `None` requests ordinary startup, including live model discovery.
    ///
    /// # Errors
    /// Rejects incomplete or invalid startup manifests.
    fn recorded_packs(&self) -> Result<Option<Value>, Error> {
        Ok(None)
    }

    /// Save or check the prepared Packs before the first Engine step.
    ///
    /// # Errors
    /// Rejects a failed write or a manifest that differs from recorded history.
    fn prepared(&self, run: RunId, packs: Value) -> Result<(), Error>;

    /// Identify the actual target immediately before a live inference call.
    /// A dispatch marks an attempt. The answer determines its outcome.
    fn dispatched(&self, _id: EffectId, _round: InferenceRoundId, _binding: &ModelBinding) {}

    /// Exact number of records to replay. The recorder must publish the
    /// verified prefix before accepting its final record. A write failure
    /// prevents the driver from starting live work.
    fn replayed_prefix_len(&self) -> u64 {
        0
    }

    /// Decide the disposition of a recorded effect and any nested file operations.
    /// Child positions identify request records in strictly increasing order,
    /// counting from zero across events, requests and answers together.
    ///
    /// # Errors
    /// Returns a recording error for malformed or incompatible history.
    fn replay(&self, provenance: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error>;

    /// Take the historical inbox batch released at the current position,
    /// after any stops at that position. Each batch is returned once.
    fn take_inbox(&self) -> Vec<String> {
        Vec::new()
    }

    /// Request replay of a cancellation at this exact check. Live cancellation
    /// always wins. The recorder persists the first observation independently.
    fn cancel_at(&self, _point: CancelAt, canceled: bool) -> bool {
        canceled
    }

    /// Preserve messages left in the inbox when the run ends.
    fn unread(&self, texts: &[String]);
}
