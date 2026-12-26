//! The effect loop answers every `Chat` effect through the inference
//! broker: the broker receives the model, messages, options and tools.
//! The Harness streams pieces to the Host's callback for `Chat` rounds
//! without changing the run's records.

use std::num::NonZeroU32;
use std::sync::Arc;

use harness_runner::recorder::{MemoryRecorder, RecordKind};
use harness_runner::{HostSink, RunSetup};
use runvil_types::{
    InferenceRound, InferenceRoundId, InferenceRoundOrigin, ModelId, SamplingTemperature,
    StreamDelta, ThinkingRequest,
};
use serde_json::Value;

use super::FIRST_RUN;
use crate::scripted::{Kept, ScriptedBroker, recorded_reply};
use crate::support::{Unused, drive_prompt, lua_prompt, parsed};

const TUNED_ROUND: &str = "---\nname: runner-broker-tuned\ndescription: one tuned round\n\
    runvil: 0\nmodels:\n  default:\n    thinking: false\n---\n\n\
    ## Only\n\n```lua\n\
    models.use('default', { temperature = 0.25, max_tokens = 64 })\n\
    local grab = tools.adhoc({ name = 'grab', description = 'Grab a value' },\n\
      function() return 'got' end)\n\
    tools.offer(grab)\n\
    messages:user('tuned round')\n\
    models.loop()\n\
    return messages[#messages].content\n\
    ```\n";

fn infers_then_chats() -> String {
    lua_prompt(
        "local inferred = models.infer('infer round')\n\
         messages:user('chat round')\n\
         models.loop()\n\
         return inferred .. '|' .. messages[#messages].content",
    )
}

#[tokio::test]
async fn broker_receives_messages_options_and_tool_schemas_and_resumes_with_responses() {
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying();
    let asked = broker.rounds();
    let setup = RunSetup::new(recorder.clone(), Arc::new(broker), Arc::new(Unused));

    let result = drive_prompt(parsed(&infers_then_chats()), setup, Unused).await;
    assert_eq!(result, Ok("re: infer round|re: chat round".to_owned()));

    let seen: Vec<String> = asked
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.messages().last().unwrap().visible_text())
        .collect();
    assert_eq!(seen, ["infer round", "chat round"]);

    let replies: Vec<Value> = recorder
        .records(FIRST_RUN)
        .iter()
        .filter(|record| record.kind == RecordKind::Answer)
        .map(|record| record.payload.clone())
        .collect();
    assert_eq!(
        replies,
        [
            recorded_reply("re: infer round"),
            recorded_reply("re: chat round")
        ]
    );

    // Tuned round options and tool schema advertisement
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying();
    let asked = broker.rounds();
    let setup = RunSetup::new(recorder, Arc::new(broker), Arc::new(Unused));
    drive_prompt(parsed(TUNED_ROUND), setup, Unused)
        .await
        .unwrap();
    let guard = asked.lock().unwrap();
    assert_eq!(guard.len(), 1);
    let request = &guard[0];
    assert_eq!(request.model(), &ModelId::new("test", "m").unwrap());
    let options = request.options();
    assert_eq!(
        (
            options.thinking,
            options.temperature.map(SamplingTemperature::get),
            options.max_tokens.map(NonZeroU32::get),
        ),
        (Some(ThinkingRequest::Disabled), Some(0.25), Some(64))
    );
    let [grab] = request.tools() else {
        panic!("expected one advertised tool")
    };
    assert_eq!(grab.name, "grab");
    assert_eq!(grab.description, "Grab a value");
    assert_eq!(grab.input_schema["type"], "object");
}

fn chat_round() -> InferenceRound {
    InferenceRound::new(InferenceRoundId::new(1), InferenceRoundOrigin::Chat)
}

fn pieces() -> Vec<StreamDelta> {
    vec![
        StreamDelta::Reasoning("hmm".to_owned()),
        StreamDelta::Text("one ".to_owned()),
        StreamDelta::Text("two".to_owned()),
    ]
}

fn collecting() -> (
    impl Fn(InferenceRound, StreamDelta) + Send + Sync + 'static,
    Kept<(InferenceRound, StreamDelta)>,
) {
    let kept = Kept::default();
    let sink = Arc::clone(&kept);
    (
        move |round, piece| sink.lock().unwrap().push((round, piece)),
        kept,
    )
}

async fn recorded(streaming: Option<HostSink>) -> Vec<(RecordKind, Value)> {
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying().emitting(pieces());
    let mut setup = RunSetup::new(recorder.clone(), Arc::new(broker), Arc::new(Unused));
    setup.streaming = streaming;

    drive_prompt(parsed(&infers_then_chats()), setup, Unused)
        .await
        .unwrap();
    recorder
        .records(FIRST_RUN)
        .into_iter()
        .map(|record| (record.kind, record.payload))
        .collect()
}

#[tokio::test]
async fn streaming_callbacks_receive_chat_round_pieces_only_and_leave_records_unchanged() {
    let prompt_str = infers_then_chats();

    // 1. Streaming enabled: callback gets pieces for Chat round only
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying().emitting(pieces());
    let handed = broker.handed();
    let (sink, collected) = collecting();
    let setup = RunSetup::new(recorder, Arc::new(broker), Arc::new(Unused)).streaming(sink);
    drive_prompt(parsed(&prompt_str), setup, Unused)
        .await
        .unwrap();
    assert_eq!(
        *collected.lock().unwrap(),
        pieces()
            .into_iter()
            .map(|piece| (chat_round(), piece))
            .collect::<Vec<_>>()
    );
    assert_eq!(*handed.lock().unwrap(), [false, true]);

    // 2. Streaming unset: no round receives a callback
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying().emitting(pieces());
    let handed_off = broker.handed();
    let setup = RunSetup::new(recorder, Arc::new(broker), Arc::new(Unused));
    drive_prompt(parsed(&prompt_str), setup, Unused)
        .await
        .unwrap();
    assert_eq!(*handed_off.lock().unwrap(), [false, false]);

    // 3. Records are identical across off, full-streaming, and partial-keeping callbacks
    let off = recorded(None).await;
    let (all, collected) = collecting();
    let streamed = recorded(Some(Arc::new(all))).await;
    assert_eq!(collected.lock().unwrap().len(), pieces().len());

    let kept_one = Kept::default();
    let sink_one = Arc::clone(&kept_one);
    let keeps_one = recorded(Some(Arc::new(move |round, piece| {
        let mut first = sink_one.lock().unwrap();
        if first.is_empty() {
            first.push((round, piece));
        }
    })))
    .await;
    assert_eq!(kept_one.lock().unwrap().len(), 1);
    assert!(!off.is_empty());
    assert_eq!(streamed, off);
    assert_eq!(keeps_one, off);
}
