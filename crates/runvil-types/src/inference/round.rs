//! The identity of each request within a run.

use serde::{Deserialize, Serialize};

/// The number the Engine assigns when it starts a model round.
///
/// All model requests in a run share one sequence starting at zero, including
/// nested calls from scripts. Match live previews to the final events by this
/// number. Concurrent requests may finish in a different order. The number is
/// local to the run and serializes as a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InferenceRoundId(u64);

impl InferenceRoundId {
    /// Returns the round numbered `id`.
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the round's number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Which part of a prompt asked for this model reply.
///
/// Use `Chat` (the default) for a conversation turn whose previews can be shown
/// as they arrive. `Infer` marks a separate `models.infer` request from a
/// script. The script uses the finished answer without adding it to the
/// conversation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceRoundOrigin {
    /// A user-facing chat turn: the reply belongs in the conversation.
    #[default]
    Chat,
    /// A programmatic inference round started by `models.infer`. The reply
    /// is a model result that the application may handle apart from the
    /// conversation.
    Infer,
}

/// One request for a model reply within a run, identified by its number and
/// what started it.
///
/// The Engine supplies both when it asks the Harness to contact a model. Use
/// the ID to match previews with the completed answer and the origin to decide
/// whether to show them in the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InferenceRound {
    /// The round's run-wide id.
    pub id: InferenceRoundId,
    /// The path that dispatched the round. [`InferenceRoundOrigin::Chat`] marks a
    /// section's `chat` round, the kind `models.loop` runs, whose live
    /// deltas the caller can stream. [`InferenceRoundOrigin::Infer`] marks a nested
    /// `models.infer` round, where only the completed reply is consumed.
    pub origin: InferenceRoundOrigin,
}

impl InferenceRound {
    /// Builds the identity of round `id`, dispatched from `origin`.
    #[must_use]
    pub fn new(id: InferenceRoundId, origin: InferenceRoundOrigin) -> InferenceRound {
        InferenceRound { id, origin }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_id_and_reply_origin_round_trip_through_serde() {
        let id = InferenceRoundId::new(7);
        assert_eq!(id.get(), 7);
        let json = serde_json::to_string(&id).expect("round id serializes");
        assert_eq!(json, "7");
        let parsed: InferenceRoundId = serde_json::from_str(&json).expect("round id deserializes");
        assert_eq!(parsed, id);

        assert_eq!(InferenceRoundOrigin::default(), InferenceRoundOrigin::Chat);
        for (origin, wire) in [
            (InferenceRoundOrigin::Chat, "\"chat\""),
            (InferenceRoundOrigin::Infer, "\"infer\""),
        ] {
            assert_eq!(
                serde_json::to_string(&origin).expect("origin serializes"),
                wire
            );
            assert_eq!(
                serde_json::from_str::<InferenceRoundOrigin>(wire).expect("origin deserializes"),
                origin
            );
        }
        let round = InferenceRound::new(id, InferenceRoundOrigin::Infer);
        assert_eq!((round.id, round.origin), (id, InferenceRoundOrigin::Infer));
    }
}
