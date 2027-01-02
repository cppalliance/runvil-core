//! List configured models and ask one for a reply.

use runvil_types::{BoxFuture, Error, ModelCatalog, ModelSelection, StreamEventSink};

use crate::{InferenceRequest, InferenceResponse};

/// The interface the Harness or a standalone caller uses to list models and
/// request one reply at a time.
///
/// Implement it to connect a model service. Return configured choices from
/// memory, advertise whether you can stream previews, and return the finished
/// response from [`Self::infer`]. The Harness polls your futures as part of the
/// run. They must own their data, be safe to move between threads, and avoid
/// blocking the thread that polls them.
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

    /// Returns the ordered catalog from memory. The Host handles provider
    /// discovery and credential lookup before configuring the broker.
    fn catalog(&self) -> ModelCatalog;

    /// Tells whether the broker can deliver previews while a reply forms.
    fn supports_streaming(&self) -> bool;

    /// Runs one model round and returns the finished reply.
    ///
    /// A streaming broker delivers previews inline, one at a time, in order
    /// and only until the future ends or is dropped. The callback returns
    /// promptly without re-entering the broker. Only a successful final
    /// response provides actionable calls. Round identity stays local.
    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>>;
}

/// A broker for running prompts that do their work without a model.
///
/// It lists an empty catalog. With the default setup a prompt can run until it
/// asks for a model, which fails with
/// [`ModelRequired`](runvil_types::ErrorCode::ModelRequired). Selecting a specific
/// model fails setup with
/// [`RequirementsUnmet`](runvil_types::ErrorCode::RequirementsUnmet). A direct
/// inference call returns [`Unavailable`](runvil_types::ErrorCode::Unavailable)
/// without sending previews. The future returned by [`Self::infer`] is
/// ready the first time you poll it.
#[derive(Debug)]
pub struct OfflineBroker;

impl InferenceBroker for OfflineBroker {
    fn catalog(&self) -> ModelCatalog {
        ModelCatalog::empty()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        _request: InferenceRequest,
        _on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        Box::pin(async { Err(Error::unavailable()) })
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use runvil_types::{ErrorCode, ModelId, phrase};

    use super::*;

    fn poll_ready<T>(mut future: BoxFuture<'static, T>) -> T {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("future was not ready at the first poll"),
        }
    }

    #[test]
    fn the_offline_broker_has_an_empty_selection_and_catalog() {
        let selection = OfflineBroker.model_selection();
        assert!(selection.selected_model.is_none());
        assert!(selection.role_models.is_empty());
        assert_eq!(OfflineBroker.catalog(), ModelCatalog::empty());
    }

    #[test]
    fn the_offline_broker_refuses_a_round_as_unavailable_at_the_first_poll() {
        let request = InferenceRequest::prompt(
            ModelId::new("test", "m").expect("a literal model name is valid"),
            "hi",
        );
        let error = poll_ready(OfflineBroker.infer(request, None))
            .expect_err("the offline broker refuses every round");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.prose, phrase(ErrorCode::Unavailable));
    }

    #[test]
    fn the_offline_broker_says_it_does_not_stream() {
        assert!(!OfflineBroker.supports_streaming());
    }
}
