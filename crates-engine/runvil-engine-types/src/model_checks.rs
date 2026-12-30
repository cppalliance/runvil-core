//! Records and replays task-local model checks made before a model request is
//! sent to the caller.
//!
//! Reach for [`ModelChecks`] inside the scheduler or a section VM when a
//! model-dependent decision (such as validating options, admitting context, or
//! planning compaction) must behave the same way on replay as during the
//! original run. Use [`input_digest`] to fingerprint large or private inputs
//! in a decision's details without copying them into the recording.
//!
//! For the model request itself and its response, emit effects through
//! [`Emitter`] and the Engine's effect pipeline instead.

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

/// Task-scoped gate for recording and replaying local model decisions.
///
/// One instance pairs an optional [`ModelDecisions`] stream with the task's
/// [`Emitter`] and a flag marking resumed runs. Cloning shares the same
/// underlying stream and emitter, so the scheduler and every section VM of a
/// task advance the same sequence in original execution order.
///
/// Use [`ModelChecks::new`] for recorded or replayed runs and
/// [`ModelChecks::unrecorded`] when the caller supplies only effect answers;
/// [`Default::default`] behaves like `ModelChecks::unrecorded(false)`.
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
    /// Creates an unrecorded [`ModelChecks`] that runs live closures directly.
    ///
    /// Choose this over [`ModelChecks::new`] when no [`ModelDecisions`] history
    /// is attached and the caller only supplies effect answers. Set `resumed`
    /// to `true` for a resumed run so [`missing`](Self::missing) allows
    /// anonymous roles to resolve later at live dispatch; pass `false` for a
    /// fresh run (matching [`Default::default`]).
    #[must_use]
    pub fn unrecorded(resumed: bool) -> Self {
        Self {
            history: None,
            resumed,
        }
    }

    /// Creates a [`ModelChecks`] backed by `history` and scoped to `emitter`'s
    /// task and event sequence.
    ///
    /// Share clones of this value across the scheduler and each section VM of
    /// the same task so every decision matches the task's original order. Pass
    /// `resumed` as `true` only when resuming a run where anonymous roles may
    /// resolve at live dispatch.
    #[must_use]
    pub fn new(history: Arc<dyn ModelDecisions>, emitter: Arc<Emitter>, resumed: bool) -> Self {
        Self {
            history: Some((history, emitter)),
            resumed,
        }
    }

    /// Reports whether `binding` lacks a required deployment for this run.
    ///
    /// Returns `true` when the run is not resumed and
    /// [`ModelBinding::deployment`] is `None`. That keeps a fresh recording
    /// with an empty catalog refusing the same operations as an unrecorded run
    /// with an empty catalog, while letting resumed runs resolve anonymous
    /// roles later at live dispatch.
    #[must_use]
    pub fn missing(&self, binding: &ModelBinding) -> bool {
        !self.resumed && binding.deployment().is_none()
    }

    /// Runs or replays one model-dependent decision using logical binding
    /// options instead of a live catalog handle identity.
    ///
    /// When created with [`ModelChecks::unrecorded`], this skips `details` and
    /// calls `live` directly, returning its result unchanged. When backed by a
    /// [`ModelDecisions`] stream, it serializes `binding`'s invocation options
    /// first (skipping `details` if that fails), then evaluates `details` once
    /// and passes `operation`, the recognized [`ModelRole`] alias (if any),
    /// the binding's invocation options, thinking requirement, minimum context,
    /// and `details` to [`ModelDecisions::decide`]. Passing `binding: None`
    /// sends JSON `null` for `role`, `requested`, `required_thinking`, and
    /// `minimum_context`. The call is stamped with [`Emitter::task`] and
    /// [`Emitter::next_seq`], which peeks without consuming a sequence number.
    /// The stream decides whether to run `live` and record its outcome or
    /// return a recorded outcome.
    ///
    /// If serializing the request or `live`'s value fails, returns
    /// [`ErrorCode::RecorderFailed`] without interrupting the run. If
    /// deserializing the returned outcome into `T` fails, calls
    /// [`ModelDecisions::invalid_outcome`], cancels the sink's interrupt handle
    /// via [`Emitter::interrupt`] (only this run if the caller supplied a
    /// private child handle), and returns [`ErrorCode::RecorderFailed`] so a
    /// prompt cannot catch and hide a corrupt recording. Because
    /// `invalid_outcome` has already fired, the interrupt handle is permanently
    /// canceled, and `history.decide` may have already advanced its stream or
    /// run `live`, retrying is unsafe after a corrupt outcome.
    ///
    /// # Errors
    ///
    /// Returns the failure from `details`, `live`, or `history`, a replay
    /// mismatch, or [`ErrorCode::RecorderFailed`] when decision data cannot be
    /// serialized or decoded.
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

/// Computes the lowercase 64-character hexadecimal SHA-256 digest of `input`'s
/// JSON serialization.
///
/// Streams bytes from [`serde_json::to_writer`] straight into the hasher
/// without allocating a serialized copy of `input`. Pass the digest inside the
/// `details` object of [`ModelChecks::decide`] to detect changes in exact
/// inputs, including private conversation data, without storing a second copy
/// every round.
///
/// Because bytes are hashed directly as `serde_json` emits them, callers are
/// responsible for deterministic field ordering and representation when
/// comparing digests across runs. On failure, no state is modified and
/// retrying is safe once `input` can serialize cleanly.
///
/// # Errors
///
/// Returns [`ErrorCode::RecorderFailed`] if `input` cannot be serialized to
/// JSON.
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
