//! Model-dependent choices that happen before a model request exists.

use serde_json::Value;

use crate::Error;

/// Supplies the results of local model checks in each task's original order.
/// A caught refusal or a decision to compact can change the next request.
/// Inputs describe the operation and the prompt's choices, independently of
/// the currently configured provider.
pub trait ModelDecisions: Send + Sync {
    /// Stop replay if the result cannot be decoded. A prompt may catch a
    /// normal refusal, but it must not be able to hide a corrupt recording.
    fn invalid_outcome(&self, error: &Error);

    /// Match `input` to the next choice before the task's `seq`-numbered
    /// event or effect. For new work, run `live` once and record its outcome,
    /// including any caught failure.
    ///
    /// # Errors
    /// Returns the operation's failure or an error if the inputs diverge.
    fn decide(
        &self,
        task: &str,
        seq: u32,
        input: Value,
        live: &mut dyn FnMut() -> Result<Value, Error>,
    ) -> Result<Value, Error>;
}
