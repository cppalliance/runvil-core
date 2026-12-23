//! Performer traits for chat effects ([`InferenceBroker`]) and timer
//! effects ([`Timer`]), plus [`OfflineBroker`], the stock broker of a Host
//! that runs prompts without a model.
//!
//! The Engine issues an [`Effect`](runvil_engine::effect::Effect) as a
//! value and waits for its
//! [`EffectAnswer`](runvil_engine::effect::EffectAnswer); a performer is
//! the Harness code that turns the one into the other. Each trait takes the
//! effect's fields and returns the answer's payload for its kind, so a
//! performer never sees the run, the recorder, or another kind's effects. The
//! effect loop owns the correlation: it hands each result back to the run
//! under the effect's id and writes the answer's record.
//!
//! Each performer returns a boxed `'static` future that the loop polls
//! inside the run's own future, beside every other effect in flight, so a
//! performer must move what its future needs into it. A performer must not
//! block while polled: one that blocks stalls every other effect of the
//! run, and the run's stop and cancel with them. A performer with blocking
//! or CPU-heavy work hands it to the Host's own runtime and awaits the
//! result. A `Vfs` effect has no performer: it is one file operation, on
//! a store of the run or, for a tool call that asked through its files,
//! on the run's filesystem, and file operations are synchronous by
//! design, so the loop answers it inline.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil_engine::effect::Round;
use runvil_engine::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog};
use runvil_engine::{BoxFuture, Error, Timestamp, ToolInfo};
pub use runvil_types::{Delta, PieceSink};

/// A panic payload's message, when it carries one.
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a panic with no message")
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
/// Each method but `supports_streaming` returns a [`BoxFuture`] for the
/// Harness to poll. The future is `Send` and `'static`. It can move
/// between threads, and it owns the data it uses.
pub trait InferenceBroker: Send + Sync {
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

/// The Host's clock, which performs each `Timer` effect as one sleep and
/// stamps each run's start.
///
/// The Harness polls each sleep inside the run's own future, so a timer
/// must not block while polled. It waits on the Host's own runtime.
pub trait Timer: Send + Sync {
    /// Resolves once `duration` has passed.
    ///
    /// The returned [`BoxFuture`] is `Send` and `'static`. It can move
    /// between threads, and it owns the data it uses.
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()>;

    /// The time now. The Harness stamps each run's
    /// `started_at` with it. The default reads the
    /// system clock.
    fn now(&self) -> Timestamp {
        // A clock before the epoch or beyond `i64` milliseconds, neither
        // reachable on a real machine, saturates to the epoch rather than
        // refusing the run.
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
            .map_or(Timestamp::UNIX_EPOCH, Timestamp::from_unix_millis)
    }
}

/// The broker of a Host that runs prompts without a model.
///
/// It lists an empty catalog. A run over it whose setup selects no model
/// therefore binds none: a prompt that asks no model runs to its end, and
/// a `models.infer` or `models.loop` fails as
/// [`ModelRequired`](runvil_engine::ErrorCode::ModelRequired) before a round reaches the
/// broker. A run whose setup selects a valid model id ends as
/// [`RequirementsUnmet`](runvil_engine::ErrorCode::RequirementsUnmet), because the list
/// lacks the selection.
///
/// A round that reaches it all the same, from a broker that hands its
/// rounds on or from code outside the Harness, fails as
/// [`Unavailable`](runvil_engine::ErrorCode::Unavailable) with that code's fixed phrase.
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
    //! Tests for the stock offline broker: each of its two futures is
    //! ready at the first poll, the list empty and the round refused, and
    //! the broker says it does not stream.

    use std::num::NonZeroU32;

    use futures_util::FutureExt as _;
    use runvil_engine::ErrorCode;
    use runvil_engine::event::ReplyOrigin;
    use runvil_engine::ids::RoundId;
    use runvil_engine::model::{ModelId, ModelInvocation};

    use super::*;

    #[test]
    fn the_offline_broker_lists_an_empty_catalog_at_the_first_poll() {
        let catalog = OfflineBroker
            .models()
            .now_or_never()
            .expect("the list is ready at the first poll")
            .expect("an empty list is not a failure");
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
        let error = OfflineBroker
            .chat(
                binding,
                vec![Message::user("hi")],
                Vec::new(),
                options,
                round,
                None,
            )
            .now_or_never()
            .expect("the refusal is ready at the first poll")
            .expect_err("the offline broker refuses every round");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(
            error.prose,
            runvil_engine::model::phrase(ErrorCode::Unavailable)
        );
    }

    #[test]
    fn the_offline_broker_says_it_does_not_stream() {
        assert!(!OfflineBroker.supports_streaming());
    }
}
