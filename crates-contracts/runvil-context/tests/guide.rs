//! Compile the introductory examples under the same runner as the other tests.

use std::pin::pin;
use std::task::{Context, Poll, Waker};

// The offline broker completes on the first poll, without a runtime or API key.
fn assert_offline(request: impl Future<Output = Result<String, runvil_types::Error>>) {
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(Err(error)) = pin!(request).poll(&mut context) else {
        panic!("expected the offline broker to reject inference immediately");
    };
    assert_eq!(error.code, runvil_types::ErrorCode::Unavailable);
}

#[test]
fn text_prompt() {
    use runvil_context::{InferenceBroker, InferenceRequest};
    use runvil_types::{Error, ModelId};

    async fn ask(broker: &dyn InferenceBroker, model: ModelId) -> Result<String, Error> {
        let request = InferenceRequest::prompt(model, "Which version do we ship?");
        Ok(broker.infer(request, None).await?.visible_text())
    }

    let model = ModelId::new("local", "reviewer").unwrap();
    assert_offline(ask(&runvil_context::OfflineBroker, model));
}

#[test]
fn highest_effort() {
    use runvil_context::InferenceRequest;
    use runvil_types::{
        Error, InferenceOptions, ModelDescriptor, ModelId, ThinkingEffort, ThinkingSupport,
    };

    fn review() -> Result<InferenceRequest, Error> {
        let info = ModelDescriptor::new(
            ModelId::new("local", "reviewer")?,
            "Reviewer",
            None,
            ThinkingSupport::Switchable,
        )
        .with_effort_levels(vec!["low".into(), "high".into()]);
        let options = InferenceOptions::default().with_effort(ThinkingEffort::Highest);
        InferenceRequest::prompt(info.id().clone(), "Review this change.")
            .with_options(options)
            .resolve_for(&info)
    }

    let request = review().unwrap();
    assert_eq!(
        request.requested_options().effort,
        Some(ThinkingEffort::Highest)
    );
    assert_eq!(request.options().effort, Some(ThinkingEffort::from("high")));
}

#[test]
fn tool_round() {
    use runvil_context::{Conversation, InferenceBroker, InferenceRequest, Record};
    use runvil_types::{Error, InferenceOptions, ModelDescriptor, ToolCall, ToolOffer, ToolReply};

    async fn follow_up(
        broker: &dyn InferenceBroker,
        info: &ModelDescriptor,
        tools: Vec<ToolOffer>,
        run_local: impl Fn(&ToolCall) -> ToolReply,
    ) -> Result<String, Error> {
        let mut history = Conversation::default();
        history.push(Record::user("Check VERSION."))?;
        let request = InferenceRequest::new(
            info.id().clone(),
            history.project()?,
            tools,
            InferenceOptions::default(),
        )?
        .resolve_for(info)?;
        let reply = broker.infer(request.clone(), None).await?;
        let calls = reply.pending_calls();
        if calls.is_empty() {
            return Ok(reply.visible_text());
        }
        let replies = calls.into_iter().map(run_local).collect();
        history.append_exchange(&reply, replies)?;
        let next = request.with_messages(history.project()?)?;
        Ok(broker.infer(next, None).await?.visible_text())
    }

    let info = ModelDescriptor::new(
        runvil_types::ModelId::new("local", "test").unwrap(),
        "",
        None,
        None,
    );
    assert_offline(follow_up(
        &runvil_context::OfflineBroker,
        &info,
        vec![],
        |call| ToolReply::error(call, "Permission denied"),
    ));
}

#[test]
fn published_examples_match_compiled_code() {
    let source = include_str!("guide.rs")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let guide = include_str!("../src/lib.rs");
    let mut count = 0;
    for block in guide.split("//! ```text").skip(1) {
        let (code, _) = block.split_once("//! ```").expect("closing fence");
        let snippet = code
            .replace("//!", "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            source.contains(&snippet),
            "update the compiled example: {snippet}"
        );
        count += 1;
    }
    assert_eq!(count, 3);
}
