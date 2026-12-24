//! Async inference broker vocabulary: [`BoxFuture`], [`RoundId`],
//! [`ReplyOrigin`], [`Round`], [`PieceSink`], [`ModelSelection`],
//! [`InferenceBroker`], and [`OfflineBroker`].

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::catalog::{ModelCatalog, ModelId, ModelRole};
use crate::error::Error;
use crate::reply::{Completion, Delta};
use crate::request::{CompletionOptions, Message, ModelBinding};
use crate::tool::ToolInfo;

/// A boxed, `Send` future that may borrow for `'a`, the same type as
/// `futures::future::BoxFuture`.
///
/// A future that owns everything it uses is a `BoxFuture<'static, T>`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Numbers one model round by its position in the run's dispatch order.
///
/// Rounds count from 0. One counter for the whole run numbers every round,
/// both a section's chat rounds and its nested `models.infer` rounds. A
/// round's `Chat` effect holds its id, and so do the thinking, reply, and
/// tool-call events reported from the round's answer. The caller can use
/// the id to pair the partial output it shows while a round runs with the
/// events that report the round's answer. When tasks run concurrently, the
/// order in which the caller answers effects can change which round gets
/// which number. Serializes as a bare number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoundId(u64);

impl RoundId {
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

/// The kind of model round that produced an assistant reply: a
/// user-facing chat turn ([`Chat`](Self::Chat)) or a programmatic
/// inference round ([`Infer`](Self::Infer)).
///
/// The default is `chat`. A `Chat` effect's round carries the same value
/// in its `origin` field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyOrigin {
    /// A user-facing chat turn: the reply belongs in the conversation.
    #[default]
    Chat,
    /// A programmatic inference round started by `models.infer`. The reply
    /// is a model result that the application may handle apart from the
    /// conversation.
    Infer,
}

/// The identity of one model round: its id and the path that dispatched
/// it. Every `Chat` effect carries one.
///
/// Ids number the run's model rounds from 0 in dispatch order. Chat rounds
/// and nested `models.infer` rounds share one sequence. The thinking,
/// reply, and tool-call events reported from the round's answer carry the
/// same id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Round {
    /// The round's run-wide id.
    pub id: RoundId,
    /// The path that dispatched the round. [`ReplyOrigin::Chat`] marks a
    /// section's `chat` round, the kind `models.loop` runs, whose live
    /// deltas the caller can stream. [`ReplyOrigin::Infer`] marks a nested
    /// `models.infer` round, where only the completed reply is consumed.
    pub origin: ReplyOrigin,
}

impl Round {
    /// Builds the identity of round `id`, dispatched from `origin`.
    #[must_use]
    pub fn new(id: RoundId, origin: ReplyOrigin) -> Round {
        Round { id, origin }
    }
}

/// The callback a broker calls with each [`Delta`] of a reply as it forms.
///
/// The callback returns at once, and it calls neither the broker nor the
/// Harness. It is an `Arc` so that a broker which wraps another broker
/// can hand the same callback to the one it wraps.
pub type PieceSink = Arc<dyn Fn(Delta) + Send + Sync>;

/// The resolved model choices a broker supplies for a new run.
///
/// The Harness uses the [`ModelRole::Default`] binding first, then
/// `selected_model`, then the first model in the catalog. Other roles
/// fall back to that default.
#[derive(Clone, Debug, Default)]
pub struct ModelSelection {
    /// The model to use when `role_models` omits the default role.
    pub selected_model: Option<ModelId>,
    /// An exact model identity for each role the broker binds.
    pub role_models: BTreeMap<ModelRole, ModelId>,
}

/// The model inference the Host supplies to the Harness.
///
/// A broker lists the models it serves, says whether it streams, and
/// performs each `Chat` effect as one model round.
///
/// The Harness polls each round inside the run's own future, so a broker
/// must not block while polled. A broker sends blocking or CPU-heavy work
/// to the Host's own runtime.
///
/// `models` and `chat` return a [`BoxFuture`] for the Harness to poll.
/// The future is `Send` and `'static`. It can move between threads, and
/// it owns the data it uses.
pub trait InferenceBroker: Send + Sync {
    /// Returns the broker's configured choices for run setup. The default
    /// leaves the selection and role map empty.
    ///
    /// This synchronous snapshot must come from memory alone, even for a
    /// replay. Keep credential lookup, discovery and transport setup out
    /// of this method.
    fn model_selection(&self) -> ModelSelection {
        ModelSelection::default()
    }

    /// Lists the models the broker serves.
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>>;

    /// Tells whether the broker calls `on_piece` while a reply forms.
    ///
    /// The answer is a hint for a Host's display: a Host that shows live
    /// text can tell the person using it that this broker streams nothing.
    /// The Harness passes `on_piece` to `chat` whatever the answer is.
    fn supports_streaming(&self) -> bool;

    /// Runs one model round and returns the finished reply.
    ///
    /// The round runs under `binding`. It sends `messages` to the model
    /// with `tools` advertised, using `options`, the fixed request settings
    /// built from `binding`. `round` holds the round's run-wide id and the
    /// path that dispatched it.
    ///
    /// `on_piece` is the callback for the reply's live pieces. A broker
    /// that streams calls it once for each piece, in the order the model
    /// produced the pieces, one call at a time, inline from the round's
    /// future, and never after that future has ended or been dropped. The
    /// callback returns at once, and it calls neither the broker nor the
    /// Harness. A broker that cannot stream leaves it unused. The
    /// finished reply is whole either way.
    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>>;
}

/// The broker of a Host that runs prompts without a model.
///
/// It lists an empty catalog. A run over it whose setup selects no model
/// therefore binds none: a prompt that asks no model runs to its end, and
/// a `models.infer` or `models.loop` fails as
/// [`ModelRequired`](crate::ErrorCode::ModelRequired) before a round reaches the
/// broker. A run whose setup selects a valid model id ends as
/// [`RequirementsUnmet`](crate::ErrorCode::RequirementsUnmet), because the list
/// lacks the selection.
///
/// A round that reaches it all the same, from a broker that hands its
/// rounds on or from code outside the Harness, fails as
/// [`Unavailable`](crate::ErrorCode::Unavailable) with that code's fixed phrase.
///
/// It streams nothing: it answers `false` to
/// [`supports_streaming`](InferenceBroker::supports_streaming) and leaves
/// each round's `on_piece` unused.
///
/// Both futures are ready at the first poll, on any executor.
#[derive(Debug)]
pub struct OfflineBroker;

impl InferenceBroker for OfflineBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        Box::pin(async { Ok(ModelCatalog::empty()) })
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn chat(
        &self,
        _binding: ModelBinding,
        _messages: Vec<Message>,
        _tools: Vec<Arc<ToolInfo>>,
        _options: CompletionOptions,
        _round: Round,
        _on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        Box::pin(async { Err(Error::unavailable()) })
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the stock offline broker and round identity types: each of
    //! the offline broker's two futures is ready at the first poll, the list
    //! empty and the round refused, and the broker says it does not stream.

    use std::num::NonZeroU32;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::error::ErrorCode;
    use crate::request::ModelInvocation;

    fn poll_ready<T>(mut future: BoxFuture<'static, T>) -> T {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("future was not ready at the first poll"),
        }
    }

    #[test]
    fn the_offline_broker_inherits_the_empty_selection() {
        let selection: crate::ModelSelection = OfflineBroker.model_selection();
        assert!(selection.selected_model.is_none());
        assert!(selection.role_models.is_empty());
    }

    #[test]
    fn the_offline_broker_lists_an_empty_catalog_at_the_first_poll() {
        let catalog = poll_ready(OfflineBroker.models()).expect("an empty list is not a failure");
        assert!(catalog.models().is_empty(), "{catalog:?}");
    }

    #[test]
    fn the_offline_broker_refuses_a_round_as_unavailable_at_the_first_poll() {
        let binding = ModelBinding::new(
            "default",
            "the round's model",
            ModelId::gateway("m").expect("a literal model name is valid"),
            ModelInvocation::new(),
            NonZeroU32::new(4096).expect("4096 is non-zero"),
        );
        let options = binding.completion_options();
        let round = Round::new(RoundId::new(0), ReplyOrigin::Chat);
        let error = poll_ready(OfflineBroker.chat(
            binding,
            vec![Message::user("hi")],
            Vec::new(),
            options,
            round,
            None,
        ))
        .expect_err("the offline broker refuses every round");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.prose, crate::error::phrase(ErrorCode::Unavailable));
    }

    #[test]
    fn the_offline_broker_says_it_does_not_stream() {
        assert!(!OfflineBroker.supports_streaming());
    }

    #[test]
    fn round_id_and_reply_origin_round_trip_through_serde() {
        let id = RoundId::new(7);
        assert_eq!(id.get(), 7);
        let json = serde_json::to_string(&id).expect("round id serializes");
        assert_eq!(json, "7");
        let parsed: RoundId = serde_json::from_str(&json).expect("round id deserializes");
        assert_eq!(parsed, id);

        assert_eq!(ReplyOrigin::default(), ReplyOrigin::Chat);
        for (origin, wire) in [
            (ReplyOrigin::Chat, "\"chat\""),
            (ReplyOrigin::Infer, "\"infer\""),
        ] {
            assert_eq!(
                serde_json::to_string(&origin).expect("origin serializes"),
                wire
            );
            assert_eq!(
                serde_json::from_str::<ReplyOrigin>(wire).expect("origin deserializes"),
                origin
            );
        }
        let round = Round::new(id, ReplyOrigin::Infer);
        assert_eq!((round.id, round.origin), (id, ReplyOrigin::Infer));
    }
}
