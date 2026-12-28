//! Task-local model choices made before a request reaches the caller.

use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::sync::Arc;

use runvil_types::{Error, ErrorCode, ModelBinding, ModelDecisions, ModelRole};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use crate::emitter::Emitter;

/// The same decision stream serves the scheduler and each section VM of a
/// task. A resumed run can resolve an anonymous role at live dispatch.
#[derive(Clone, Default)]
pub struct ModelChecks {
    history: Option<(Arc<dyn ModelDecisions>, Arc<Emitter>)>,
    resumed: bool,
}

impl fmt::Debug for ModelChecks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelChecks")
            .field(
                "task",
                &self.history.as_ref().map(|(_, emitter)| emitter.task()),
            )
            .field("resumed", &self.resumed)
            .finish_non_exhaustive()
    }
}

impl ModelChecks {
    /// Check operations locally when the caller supplies only effect answers.
    #[must_use]
    pub fn unrecorded(resumed: bool) -> Self {
        Self {
            history: None,
            resumed,
        }
    }

    /// Scopes the run's decisions to the task currently executing.
    #[must_use]
    pub fn new(history: Arc<dyn ModelDecisions>, emitter: Arc<Emitter>, resumed: bool) -> Self {
        Self {
            history: Some((history, emitter)),
            resumed,
        }
    }

    /// A fresh recording with an empty catalog must still refuse the same
    /// operations as an ordinary run with an empty catalog.
    #[must_use]
    pub fn missing(&self, binding: &ModelBinding) -> bool {
        !self.resumed && binding.deployment().is_none()
    }

    /// Match only the logical selection. A catalog handle keeps its current
    /// identity for live work, while the decision records only its options.
    ///
    /// # Errors
    /// Returns the original refusal, a mismatch, or invalid decision data.
    pub fn decide<T: Serialize + DeserializeOwned>(
        &self,
        operation: &str,
        binding: Option<&ModelBinding>,
        details: impl FnOnce() -> Result<Value, Error>,
        mut live: impl FnMut() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let Some((history, emitter)) = &self.history else {
            return live();
        };
        let role = binding.and_then(|binding| {
            ModelRole::ALL
                .into_iter()
                .map(ModelRole::as_str)
                .find(|role| *role == binding.alias())
        });
        // Move both owned JSON trees directly into the recording.
        let requested = checked(serde_json::to_value(binding.map(ModelBinding::invocation)))?;
        let thinking = binding.and_then(ModelBinding::required_thinking);
        let minimum = binding
            .and_then(ModelBinding::minimum_context)
            .map(std::num::NonZero::get);
        let input = Value::Object(Map::from_iter([
            ("operation".into(), operation.into()),
            ("role".into(), role.into()),
            ("requested".into(), requested),
            ("required_thinking".into(), thinking.into()),
            ("minimum_context".into(), minimum.into()),
            ("details".into(), details()?),
        ]));
        let outcome = history.decide(
            &emitter.task().to_string(),
            emitter.next_seq(),
            input,
            &mut || checked(serde_json::to_value(live()?)),
        )?;
        checked(serde_json::from_value(outcome)).inspect_err(|error| {
            history.invalid_outcome(error);
            emitter.interrupt();
        })
    }
}

fn checked<T>(result: serde_json::Result<T>) -> Result<T, Error> {
    result.map_err(|cause| {
        Error::from_text(ErrorCode::RecorderFailed, "invalid model decision").with_cause(&cause)
    })
}

/// Guard a choice against changes to the exact input, including private
/// conversation data, without saving a second conversation every round.
///
/// # Errors
/// Returns a recorder failure if the input cannot be serialized.
pub fn input_digest(input: &impl Serialize) -> Result<String, Error> {
    struct Sink(Sha256);

    impl io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut sink = Sink(Sha256::new());
    checked(serde_json::to_writer(&mut sink, input))?;
    let mut digest = String::with_capacity(64);
    for byte in sink.0.finalize() {
        let _ = write!(digest, "{byte:02x}");
    }
    Ok(digest)
}
