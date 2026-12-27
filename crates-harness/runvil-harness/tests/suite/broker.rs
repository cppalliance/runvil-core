//! Both kinds of round reach the selected model. The Harness keeps
//! the round id and origin in each recorded reply.

use std::sync::Arc;

use runvil_harness::RunSetup;
use runvil_harness::harness::{MemoryRecorder, RecordKind};
use runvil_types::ModelId;
use serde_json::json;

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
async fn the_harness_records_the_id_and_origin_of_each_round_on_the_selected_model() {
    let model_id = ModelId::new("test", MODEL).expect("valid model id");
    let broker = SuiteBroker::echo(model_id.clone(), MODEL);
    let recorder = Arc::new(MemoryRecorder::new());
    let setup = RunSetup::new(
        recorder.clone(),
        broker.clone(),
        Arc::new(tokio::time::sleep),
    )
    .selected_model(model_id.clone());
    let report = launch(INFERS_THEN_CHATS, setup)
        .run()
        .await
        .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("re: infer round|re: chat round".to_owned())
    );
    assert_eq!(
        *broker.requested.lock().expect("the request log is healthy"),
        [model_id.clone(), model_id]
    );
    let replies: Vec<_> = recorder
        .records(report.run_id)
        .into_iter()
        .filter(|record| {
            record.kind == RecordKind::Event && record.payload["kind"] == "assistant_reply"
        })
        .map(|record| {
            json!([
                record.payload["round"],
                record.payload["origin"],
                record.payload["text"]
            ])
        })
        .collect();
    assert_eq!(
        replies,
        [
            json!([0, "infer", "re: infer round"]),
            json!([1, "chat", "re: chat round"])
        ]
    );
}

#[tokio::test]
async fn a_local_model_id_can_be_selected_from_the_brokers_catalog() {
    let local_id = ModelId::new("local", "llama").expect("valid local model id");
    let broker = SuiteBroker::echo(local_id.clone(), MODEL);
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker.clone(),
        Arc::new(tokio::time::sleep),
    )
    .selected_model(local_id.clone());
    let report = launch(INFERS_THEN_CHATS, setup)
        .run()
        .await
        .expect("the run is reported");
    assert_eq!(
        report.result,
        Ok("re: infer round|re: chat round".to_owned())
    );
    assert_eq!(
        *broker.requested.lock().expect("the request log is healthy"),
        [local_id.clone(), local_id]
    );
}
