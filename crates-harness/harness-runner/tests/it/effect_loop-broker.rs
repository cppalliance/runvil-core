//! The effect loop answers every `Chat` effect through the inference
//! broker: the broker receives each round's `Round`, options, and tool
//! schemas, and streams pieces to the Host's callback for `Chat` rounds
//! without changing the run's records.

use std::num::NonZeroU32;
use std::sync::Arc;

use harness_runner::performers::Delta;
use harness_runner::recorder::{MemoryRecorder, RecordKind};
use harness_runner::{HostSink, RunSetup};
use runvil_engine::effect::Round;
use runvil_engine::event::ReplyOrigin;
use runvil_engine::ids::RoundId;
use runvil_engine::model::Temperature;
use serde_json::{Value, json};

use super::FIRST_RUN;
use crate::scripted::{Kept, ScriptedBroker};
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
async fn broker_receives_rounds_options_and_tool_schemas_and_resumes_with_completions() {
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying();
    let asked = broker.asked();
    let setup = RunSetup::new(recorder.clone(), Arc::new(broker), Arc::new(Unused));

    let result = drive_prompt(parsed(&infers_then_chats()), setup, Unused).await;
    assert_eq!(result, Ok("re: infer round|re: chat round".to_owned()));

    let seen: Vec<(String, Round)> = asked
        .lock()
        .unwrap()
        .iter()
        .map(|(last, round, _, _)| (last.clone(), *round))
        .collect();
    assert_eq!(
        seen,
        vec![
            (
                "infer round".to_owned(),
                Round::new(RoundId::new(0), ReplyOrigin::Infer)
            ),
            (
                "chat round".to_owned(),
                Round::new(RoundId::new(1), ReplyOrigin::Chat)
            ),
        ]
    );

    let replies: Vec<Value> = recorder
        .records(FIRST_RUN)
        .iter()
        .filter(|record| record.kind == RecordKind::Answer)
        .map(|record| record.payload["Chat"]["Ok"]["reply"].clone())
        .collect();
    assert_eq!(
        replies,
        vec![json!("re: infer round"), json!("re: chat round")]
    );

    // Tuned round options and tool schema advertisement
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying();
    let asked = broker.asked();
    let setup = RunSetup::new(recorder, Arc::new(broker), Arc::new(Unused));
    drive_prompt(parsed(TUNED_ROUND), setup, Unused)
        .await
        .unwrap();
    let guard = asked.lock().unwrap();
    assert_eq!(guard.len(), 1);
    let (_, _, options, advertised) = &guard[0];
    assert_eq!(
        (
            options.model(),
            options.thinking(),
            options.temperature().map(Temperature::get),
            options.max_tokens().map(NonZeroU32::get),
        ),
        ("m", Some(false), Some(0.25), Some(64))
    );
    assert_eq!(advertised, &["grab"]);
}

fn infer_round() -> Round {
    Round::new(RoundId::new(0), ReplyOrigin::Infer)
}

fn chat_round() -> Round {
    Round::new(RoundId::new(1), ReplyOrigin::Chat)
}

fn pieces() -> Vec<Delta> {
    vec![
        Delta::Reasoning("hmm".to_owned()),
        Delta::Text("one ".to_owned()),
        Delta::Text("two".to_owned()),
    ]
}

fn collecting() -> (
    impl Fn(Round, Delta) + Send + Sync + 'static,
    Kept<(Round, Delta)>,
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
    assert_eq!(
        *handed.lock().unwrap(),
        vec![(infer_round(), false), (chat_round(), true)]
    );

    // 2. Streaming unset: no round receives a callback
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying().emitting(pieces());
    let handed_off = broker.handed();
    let setup = RunSetup::new(recorder, Arc::new(broker), Arc::new(Unused));
    drive_prompt(parsed(&prompt_str), setup, Unused)
        .await
        .unwrap();
    assert_eq!(
        *handed_off.lock().unwrap(),
        vec![(infer_round(), false), (chat_round(), false)]
    );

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
