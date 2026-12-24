//! The inference broker a launcher hands each run's `RunSetup`: a section's own
//! round reaches it with origin `Chat`, and a nested `models.infer` round
//! with origin `Infer`, each under its run-wide round id.

use std::sync::Arc;

use harness_client::TokioTimer;
use runvil::RunSetup;
use runvil::effect::Round;
use runvil::event::ReplyOrigin;
use runvil::harness::MemoryRecorder;
use runvil::ids::RoundId;
use runvil::model::ModelId;

use crate::support::{SuiteBroker, launch};

/// The one model the scripted broker lists and the Host selects.
const MODEL: &str = "scripted-model";

/// A program that infers once and then chats once: the nested round
/// first, then the section's own round over its message list.
const INFERS_THEN_CHATS: &str = "---\nname: rounds\ndescription: infers then chats\n\
    runvil: 0\n---\n\n\
    ## Only\n\n```lua\n\
    local inferred = models.infer('infer round')\n\
    messages:user('chat round')\n\
    models.loop()\n\
    return inferred .. '|' .. messages[#messages].content\n\
    ```\n";

#[tokio::test]
async fn a_sections_round_reaches_the_broker_as_chat_and_a_nested_infer_round_as_infer() {
    let model_id = ModelId::gateway(MODEL).expect("valid model id");
    let broker = SuiteBroker::echo(model_id.clone(), MODEL);
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker.clone(),
        Arc::new(TokioTimer),
    )
    .selected_model(model_id);
    let report = launch(INFERS_THEN_CHATS, setup)
        .run()
        .await
        .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("re: infer round|re: chat round".to_owned())
    );
    assert_eq!(
        *broker.rounds.lock().expect("the round log is healthy"),
        [
            Round::new(RoundId::new(0), ReplyOrigin::Infer),
            Round::new(RoundId::new(1), ReplyOrigin::Chat),
        ],
        "each round reaches the broker numbered in dispatch order, under the path that sent it"
    );
}

#[tokio::test]
async fn a_non_gateway_model_id_can_be_selected_from_the_brokers_catalog() {
    let local_id = ModelId::new("local", "llama").expect("valid non-gateway model id");
    let broker = SuiteBroker::echo(local_id.clone(), MODEL);
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker,
        Arc::new(TokioTimer),
    )
    .selected_model(local_id);
    let report = launch(INFERS_THEN_CHATS, setup)
        .run()
        .await
        .expect("the run is reported");
    assert_eq!(
        report.result,
        Ok("re: infer round|re: chat round".to_owned())
    );
}
