//! Standalone cross-revision benchmark. Build with scripts/bench/run.py.
use base64::Engine as _;
use runvil_speech::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
use runvil_speech::{RealtimeSession, SpeechConfig, SpeechModel, SpeechService, SpeechTuning};
use std::time::Instant;

#[cfg(count_allocations)]
mod counter;

async fn run(session: &mut RealtimeSession, native: Option<&[i16]>) {
    let cases = if native.is_some() {
        &["native"][..]
    } else {
        &[
            "pcm-10s",
            "pcm-100ms",
            "pcm-20ms",
            "owned-100ms",
            "json-100ms",
            "silent-100ms",
            "commit-1s",
        ]
    };
    let repeats: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    for &case in cases {
        let chunk = match case {
            "pcm-10s" => 240_000,
            "pcm-20ms" => 480,
            _ => 2400,
        };
        let count = if case == "commit-1s" {
            10
        } else {
            240_000 / chunk
        };
        let samples: Vec<i16> = (0..chunk)
            .map(|i| {
                if case == "silent-100ms" {
                    0
                } else {
                    (i % 80) as i16 * 400 - 16000
                }
            })
            .collect();
        let json = serde_json::json!({
            "type": "input_audio_buffer.append",
            "audio": base64::engine::general_purpose::STANDARD.encode(
                samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>())
        });
        for iteration in 0..=repeats {
            // Input formation is the producer's cost. Measure ingestion
            // of the same pre-existing payloads on every revision.
            let mut owned = (case == "owned-100ms").then(|| vec![samples.clone(); count]);
            let mut events = (case == "json-100ms").then(|| vec![json.clone(); count]);
            #[cfg(count_allocations)]
            counter::reset();
            let start = Instant::now();
            if let Some(pcm) = native {
                for block in pcm.chunks(chunk) {
                    session.append_pcm16(block).await.unwrap();
                }
            } else if let Some(blocks) = owned.as_mut() {
                for block in blocks.drain(..) {
                    #[cfg(owned_pcm)]
                    session.append_pcm16_owned(block).await.unwrap();
                    #[cfg(not(owned_pcm))]
                    session.append_pcm16(&block).await.unwrap();
                }
            } else if let Some(events) = events.as_mut() {
                for event in events.drain(..) {
                    session.send(event).await.unwrap();
                }
            } else {
                for _ in 0..count {
                    session.append_pcm16(&samples).await.unwrap();
                }
            }
            let commit = matches!(case, "commit-1s" | "native");
            if commit {
                session.commit().await.unwrap();
            } else {
                session.clear().await.unwrap();
            }
            let response = loop {
                let event = session.next_event().await.expect("session terminated");
                match event["type"].as_str().unwrap() {
                    "input_audio_buffer.cleared" if !commit => break event,
                    "conversation.item.input_audio_transcription.completed" if commit => {
                        break event;
                    }
                    "input_audio_buffer.committed" | "conversation.item.created" if commit => {}
                    _ => panic!("unexpected event: {event}"),
                }
            };
            let ns = start.elapsed().as_nanos();
            #[cfg(count_allocations)]
            let metrics = counter::read();
            if commit {
                let text = response["transcript"].as_str().unwrap();
                if native.is_some() {
                    assert!(text.to_lowercase().contains("country"), "{text}");
                    if iteration == 0 || std::env::var_os("BENCH_TRANSCRIPTS").is_some() {
                        eprintln!("{text}");
                    }
                } else {
                    assert_eq!(text, "test phrase");
                }
            }
            if iteration != 0 {
                #[cfg(count_allocations)]
                println!(
                    "{case},{iteration},{ns},{},{},{}",
                    metrics[0], metrics[1], metrics[2]
                );
                #[cfg(not(count_allocations))]
                println!("{case},{iteration},{ns},,,");
            }
        }
    }
}

fn native_config() -> SpeechConfig {
    let path = |key| std::path::PathBuf::from(std::env::var_os(key).expect(key));
    let model = path("RUNVIL_WHISPER_MODEL");
    SpeechConfig::new(
        path("RUNVIL_WHISPER_LIBRARY"),
        path("RUNVIL_SILERO_MODEL"),
        SpeechModel::new("interim", &model).unwrap(),
        Some(SpeechModel::new("final", model).unwrap()),
        SpeechTuning::new(15, 600_000, Vec::new()).unwrap(),
    )
    .unwrap()
    .cpu_only()
}

fn main() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    if std::env::args().nth(2).as_deref() == Some("native") {
        let reader =
            hound::WavReader::open(std::env::var_os("RUNVIL_WHISPER_AUDIO").unwrap()).unwrap();
        assert_eq!(
            (reader.spec().channels, reader.spec().sample_rate),
            (1, 16000)
        );
        let samples: Vec<_> = reader.into_samples::<i16>().map(Result::unwrap).collect();
        let pcm: Vec<_> = samples
            .chunks_exact(2)
            .flat_map(|s| [s[0], s[0].midpoint(s[1]), s[1]])
            .collect();
        let service = SpeechService::new()
            .load(
                native_config(),
                None,
                &tokio_util::sync::CancellationToken::new(),
            )
            .unwrap();
        let mut session = service.open_session().unwrap();
        runtime.block_on(async {
            session.next_event().await.unwrap();
            run(&mut session, Some(&pcm)).await;
            drop(session);
            tokio::task::spawn_blocking(move || service.shutdown())
                .await
                .unwrap();
        });
    } else {
        let decoder = ScriptedDecoder::new();
        for _ in 0..=std::env::args().nth(1).unwrap().parse::<usize>().unwrap() {
            decoder.push_text("test phrase");
        }
        let service = scripted_service(
            ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(decoder),
            15,
            600_000,
        )
        .unwrap();
        let mut session = service.open_session().unwrap();
        runtime.block_on(async {
            session.next_event().await.unwrap();
            run(&mut session, None).await;
            drop(session);
            tokio::task::spawn_blocking(move || service.shutdown())
                .await
                .unwrap();
        });
    }
}
