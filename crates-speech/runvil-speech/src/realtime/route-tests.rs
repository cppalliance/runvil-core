//! Tests for the wire errors the route builds from session errors.

use super::session_error;
use crate::audio::AudioError;
use crate::realtime::session::SessionError;

#[test]
fn too_much_unfinalized_audio_names_the_retained_and_requested_durations_and_the_limit() {
    let error = session_error(
        &SessionError::Audio(AudioError::BufferTooLong {
            maximum_seconds: 30,
            retained_ms: 24_000,
            requested_ms: 12_000,
        }),
        Some("client_append".to_owned()),
    );

    assert_eq!(
        serde_json::to_value(error.into_server_event("evt_audio_limit".to_owned())).unwrap(),
        serde_json::json!({
            "event_id": "evt_audio_limit",
            "type": "error",
            "error": {
                "type": "overload_error",
                "code": "too_much_unfinalized_audio",
                "message": "Unfinalized audio exceeds 30 seconds: 24000 ms retained, 12000 ms requested",
                "param": "audio",
                "event_id": "client_append"
            }
        })
    );
}

#[tokio::test]
async fn a_ready_interim_error_does_not_reject_the_commit() {
    use super::{RoutePolicy, SessionRegistry, Transport, admit, handle_event};
    use crate::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
    use tokio::sync::mpsc;

    let interim = ScriptedDecoder::new();
    interim.push_error("caption failed");
    let factory = ScriptedModelFactory::new(interim).with_final(ScriptedDecoder::new());
    let service = scripted_service(factory, 15, 500).expect("start service");
    let (registration, lease) =
        admit(&service.state, &SessionRegistry::default()).expect("session");
    let mut session = super::Session::new(registration, Some(lease));
    let (_, incoming) = mpsc::channel(1);
    let (outgoing, mut events) = mpsc::channel(8);
    let mut socket = Transport::Local {
        incoming,
        outgoing,
        pending: std::collections::VecDeque::new(),
    };
    assert!(
        super::append_audio(
            &mut socket,
            &mut session,
            crate::audio::AudioChunk::Pcm(vec![16000; 24000]),
            None,
            &RoutePolicy::default()
        )
        .await
    );
    session.schedule_interim().expect("schedule caption");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !session.interim_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("caption done");
    assert!(
        handle_event(
            &mut socket,
            &mut session,
            super::parse_frame(
                &r#"{"type":"input_audio_buffer.commit","event_id":"commit-1"}"#.into()
            ),
            &RoutePolicy::default()
        )
        .await
    );
    let error = serde_json::to_value(events.try_recv().expect("caption error")).unwrap();
    assert_eq!(error["type"], "error");
    assert!(error["error"].get("event_id").is_none());
    assert_eq!(
        serde_json::to_value(events.try_recv().expect("receipt")).unwrap()["type"],
        "input_audio_buffer.committed"
    );
    assert_eq!(
        serde_json::to_value(events.try_recv().expect("item")).unwrap()["type"],
        "conversation.item.created"
    );
}

#[tokio::test]
async fn queued_audio_stops_on_errors_preserves_ids_and_respects_clear_and_commit() {
    use crate::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
    let decoder = ScriptedDecoder::new();
    decoder.push_text("after error");
    let service = scripted_service(
        ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(decoder),
        15,
        600_000,
    )
    .unwrap();
    let mut session = service.open_session().unwrap();
    session.next_event().await.unwrap();
    // The current-thread runtime won't run the route until these eight
    // commands have filled the queue.
    session.append_pcm16(&[0; 2400]).await.unwrap();
    for id in ["bad-1", "bad-2"] {
        session
            .send(serde_json::json!({
                "type": "input_audio_buffer.append", "audio": "%%%", "event_id": id
            }))
            .await
            .unwrap();
    }
    session.append_pcm16(&[0; 480]).await.unwrap();
    session.clear().await.unwrap();
    session.append_pcm16(&vec![16000; 21_600]).await.unwrap();
    session.append_pcm16(&[16000; 2400]).await.unwrap();
    session.commit().await.unwrap();

    for id in ["bad-1", "bad-2"] {
        let error = session.next_event().await.unwrap();
        assert_eq!(error["error"]["event_id"], id);
        assert_eq!(error["error"]["code"], "invalid_base64_audio");
    }
    for expected in [
        "input_audio_buffer.cleared",
        "input_audio_buffer.committed",
        "conversation.item.created",
        "conversation.item.input_audio_transcription.completed",
    ] {
        let event = session.next_event().await.unwrap();
        assert_eq!(event["type"], expected, "{event}");
        if expected == "conversation.item.input_audio_transcription.completed" {
            assert_eq!(event["usage"]["seconds"], 1.0);
            assert_eq!(event["transcript"], "after error");
        }
    }
}

#[tokio::test]
async fn wire_lookahead_batches_only_ready_short_appends() {
    use super::{Incoming, Message, Transport};
    use tokio::sync::mpsc;

    // A channel makes the set of frames ready on each poll deterministic.
    let (frames, incoming) = mpsc::channel(10);
    let (outgoing, _events) = mpsc::channel(1);
    let mut transport = Transport::Local {
        incoming,
        outgoing,
        pending: std::collections::VecDeque::new(),
    };
    let mut storage = super::BytesMut::new();
    let mut append = || {
        Incoming::from_frame(
            Message::Text(r#"{"type":"input_audio_buffer.append","audio":"AAA="}"#.into()),
            &mut storage,
        )
    };
    assert!(transport.queued_appends().is_empty());
    for _ in 0..8 {
        frames.try_send(append()).unwrap();
    }
    frames
        .try_send(Incoming::Wire(Message::Ping(b"live".to_vec().into())))
        .unwrap();
    frames.try_send(append()).unwrap();

    let batch = transport.queued_appends();
    assert_eq!(batch.len(), 7);
    assert!(batch.iter().all(Incoming::is_short_append));
    let mut next = transport.queued_appends();
    assert!(next.pop_front().unwrap().is_short_append());
    assert!(matches!(
        next.pop_front(),
        Some(Incoming::Wire(Message::Ping(_)))
    ));
    assert!(next.is_empty());
    assert_eq!(transport.queued_appends().len(), 1);
}

#[test]
fn short_appends_release_the_socket_buffer_and_reuse_storage_across_batches() {
    use super::{BytesMut, ClientEvent, Incoming, MAX_BATCH, Message, SHORT_BASE64};
    use axum::extract::ws::Utf8Bytes;

    let mut storage = BytesMut::new();
    let mut receive = BytesMut::with_capacity(8192);
    let mut first = None;
    for _ in 0..2 {
        let mut held = Vec::new();
        for index in 0..MAX_BATCH {
            let payload = index.to_string().repeat(SHORT_BASE64);
            let frame = format!(r#"{{"type":"input_audio_buffer.append","audio":"{payload}"}}"#);
            receive.extend_from_slice(frame.as_bytes());
            let text = Utf8Bytes::try_from(receive.split().freeze()).unwrap();
            let Incoming::Event(Ok(ClientEvent::Append { audio, .. })) =
                Incoming::from_frame(Message::Text(text), &mut storage)
            else {
                panic!("expected an audio append");
            };
            held.push(audio);
            assert!(
                receive.try_reclaim(8192),
                "the socket can read the next frame"
            );
        }
        let start = held[0].as_ptr();
        assert_eq!(*first.get_or_insert(start), start);
        for (index, audio) in held.iter().enumerate() {
            assert_eq!(
                audio.as_ref(),
                index.to_string().repeat(SHORT_BASE64).as_bytes()
            );
        }
    }
}
