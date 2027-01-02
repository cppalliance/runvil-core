//! Optional per-execution history. The driver retains control of dispatch,
//! ordering and cancellation. A history supplies inputs, never performers.

use runvil_engine::Prompt;
use runvil_engine::effect::{EffectAnswer, EffectId};
use runvil_engine::ids::Provenance;
use runvil_engine::vfs::VfsOp;
use runvil_types::{
    BoxFuture, Error, InferenceRoundId, ModelBinding, ModelCatalog, ModelSelection, PackId,
    Timestamp, ToolId,
};
use serde_json::Value;

use crate::recorder::RunId;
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

/// Prepares live tool calls and renders independently of inference.
pub trait LiveServices: Send + Sync {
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
/// Startup and input restoration precede opening the recorder. Pack preparation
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

    /// Return the Pack manifest, catalog and selection when startup is ready for replay.
    /// `None` requests ordinary startup, using the configured broker catalog.
    ///
    /// # Errors
    /// Rejects incomplete or invalid startup manifests.
    fn recorded_inputs(&self) -> Result<Option<(Value, ModelCatalog, ModelSelection)>, Error> {
        Ok(None)
    }

    /// Return the archived startup inference refusal for a replayed offline run.
    ///
    /// # Errors
    /// Rejects a malformed refusal entry in the startup manifest.
    fn recorded_refusal(&self) -> Result<Option<Error>, Error> {
        Ok(None)
    }

    /// Save or check the prepared Packs and model snapshot before the first Engine step.
    ///
    /// # Errors
    /// Rejects a failed write or a manifest that differs from recorded history.
    fn prepared(
        &self,
        run: RunId,
        packs: Value,
        catalog: &ModelCatalog,
        selection: &ModelSelection,
    ) -> Result<(), Error>;

    /// Identifies the live target and final request options after tool validation.
    /// A dispatch marks an attempt. The answer determines its outcome.
    fn dispatched(
        &self,
        _id: EffectId,
        _round: InferenceRoundId,
        _binding: &ModelBinding,
        _options: &runvil_types::InferenceOptions,
    ) {
    }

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

    /// Preserve messages left in the inbox when the run ends.
    fn unread(&self, texts: &[String]);
}
