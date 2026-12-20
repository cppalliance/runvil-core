use std::sync::Arc;

use runvil::effect::Round;
use runvil::harness::{InferenceBroker, PieceSink};
use runvil::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog};
use runvil::{BoxFuture, Error, ToolInfo};

use crate::answer;
use crate::session::Shared;

pub(crate) struct JournalBroker {
    shared: Arc<Shared>,
    inner: Arc<dyn InferenceBroker>,
}

impl JournalBroker {
    pub(crate) fn new(shared: Arc<Shared>, inner: Arc<dyn InferenceBroker>) -> Self {
        JournalBroker { shared, inner }
    }
}

impl InferenceBroker for JournalBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let shared = Arc::clone(&self.shared);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let catalog = inner.models().await;
            shared.arm_stall();
            catalog
        })
    }

    fn supports_streaming(&self) -> bool {
        self.inner.supports_streaming()
    }

    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        let shared = Arc::clone(&self.shared);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let claim = shared.claim_round(round.id.get());
            let model = binding.id().clone();
            let (pin, model) = (&shared, &model);
            let live = move || async move {
                pin.bind(model).await;
                inner
                    .chat(binding, messages, tools, options, round, on_piece)
                    .await
            };
            shared
                .answer(claim, answer::chat, live, answer::of_chat)
                .await
        })
    }
}
